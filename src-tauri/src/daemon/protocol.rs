// allow: SIZE_OK — Daemon wire protocol framing, request/response models, and stream encoding
use crate::remote::auth::{DeviceInfo, DevicePermission};
use crate::remote::protocol::RemoteActiveDesktopSelection;
use crate::remote::state::{RemoteGatewayConfig, RemoteNetworkMode};
use crate::session::PersistedWorkspaceSession;
use crate::ssh::tunnel::{TunnelHostIdentity, TunnelSpec, TunnelView};
use crate::terminal::output_hub::ReplayGap;
use crate::terminal::TerminalSignal;
use crate::worktree::WorktreeIdentity;
use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::PathBuf;

/// Local owner sockets serve `SubscribeGrid` frames from the daemon's shared screen mirror.
pub const GRID_FRAMES_CAPABILITY: &str = "gridFramesV1";
/// Batched terminal identities for listing without per-session requests.
pub const LIST_SESSION_SUMMARIES_CAPABILITY: &str = "listSessionSummariesV1";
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
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GridResize {
    pub cols: u16,
    pub rows: u16,
}

#[cfg(not(any(feature = "qa-protocol-bump", feature = "qa-protocol-next")))]
pub const DAEMON_PROTOCOL_VERSION: u32 = 6;
/// QA build only (feature qa-protocol-bump): a future protocol, to test the mismatch path.
#[cfg(all(feature = "qa-protocol-bump", not(feature = "qa-protocol-next")))]
pub const DAEMON_PROTOCOL_VERSION: u32 = 7;
/// QA build only (feature qa-protocol-next): the *next* protocol revision, from this same source,
/// with nothing else enabled.
///
/// The Phase 3 `mixed-generation-replacement-and-crash` case needs two real daemon builds that
/// answer a handshake with different revisions, and `qa-protocol-bump` cannot supply the second one:
/// it implies `local-split-qa`, which also changes QA-barrier behaviour, the launchd job environment,
/// the gateway port and the owner probe. This feature moves the single constant that case measures,
/// so a `qa-protocol-next` build differs from a default build in the protocol revision and nothing
/// else. Neither default nor release builds enable it, and it implies no other feature.
///
/// The arms keep bare integer literals and the default arm stays first: QA scripts under `scripts/`
/// read this constant with a digits-only regex and take the first match as the revision a normal
/// build speaks.
#[cfg(feature = "qa-protocol-next")]
pub const DAEMON_PROTOCOL_VERSION: u32 = 7;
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
/// Advertised in `GetCapabilities` by a daemon that serves `ReferenceChatFile` and
/// `StructuredChatForward`, the requests that forward a pane's chat to the paired host owning it.
///
/// A daemon older than the GUI cannot decode either request and answers it with a code-less
/// `Malformed request`, so the GUI negotiates this name first and never sends one to it.
pub const PANE_CHAT_FORWARD_CAPABILITY: &str = "paneChatForwardV1";
/// Advertised in `GetCapabilities` by a daemon that spawns `TerminalStartup::AgentLaunch`.
pub const AGENT_LAUNCH_CAPABILITY: &str = "agentLaunchV1";
/// Advertised in `GetCapabilities` by a daemon that spawns `TerminalStartup::SetupCommand`.
pub const SETUP_COMMAND_CAPABILITY: &str = "setupCommandV1";
/// Advertised in `GetCapabilities` by a daemon that serves `AgentMemoryBlock`.
pub const AGENT_MEMORY_BLOCK_CAPABILITY: &str = "agentMemoryBlockV1";
/// Advertised by a host that accepts `agentContinue` and builds the continuation argv itself.
pub const TERMINAL_CONTINUE_CAPABILITY: &str = "terminalContinueV1";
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

// Team-machine capabilities. Each is advertised in `GetCapabilities` only by a daemon that serves
// the matching requests, so a client negotiates the name on the connection that would carry them
// and never infers support from another capability. None of them bumps the protocol version.

/// Supervisor chat ops (`DaemonRequest::SupervisorChatV1`).
pub const SUPERVISOR_CHAT_CAPABILITY: &str = "supervisorChatV1";
/// Agent guard rules (`AgentGuardRules{Get,Set}`) and the [`AgentGuardEvent`] stream.
pub const AGENT_GUARD_V1: &str = "agentGuardV1";
/// Inbox asks and answers (`agent_control::AskPayload`, `InboxAnswerPayload`, `InboxCancelPayload`).
pub const INBOX_ASK_V1: &str = "inboxAskV1";
/// Session triage state (`agent_control::TriagePayload`).
pub const SESSION_TRIAGE_V1: &str = "sessionTriageV1";
/// Scheduled and after-turn sends (`agent_control::ScheduledSendPayload`).
pub const SCHEDULED_SEND_V1: &str = "scheduledSendV1";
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
/// Commit attribution ([`CommitOwnerResolveReq`]).
pub const COMMIT_ATTRIBUTION_V1: &str = "commitAttributionV1";
/// Provider account profiles and their fallback chain.
pub const ACCOUNT_PROFILES_V1: &str = "accountProfilesV1";
/// Resource-pressure workload windows ([`WorkloadWindowAcquireReq`]).
pub const RESOURCE_PRESSURE_V1: &str = "resourcePressureV1";
/// Worktree custody: who holds a managed worktree.
pub const WORKTREE_CUSTODY_V1: &str = "worktreeCustodyV1";
/// Worktree landing (merge back into the base branch).
pub const WORKTREE_LAND_V1: &str = "worktreeLandV1";
/// Browser login by cookie handoff.
pub const WEB_LOGIN_COOKIE_V1: &str = "webLoginCookieV1";
/// Loopback previews of a host's dev servers.
pub const PREVIEW_LOOPBACK_V1: &str = "previewLoopbackV1";

/// Every team-machine capability, in declaration order.
pub const TEAM_MACHINE_CAPABILITIES: [&str; 16] = [
    AGENT_GUARD_V1,
    INBOX_ASK_V1,
    SESSION_TRIAGE_V1,
    SCHEDULED_SEND_V1,
    INPUT_ACK_V1,
    REPLAY_SAFE_V1,
    SCHEMA_GATE_V1,
    DEVICE_LOGS_V1,
    HISTORY_SEARCH_V1,
    COMMIT_ATTRIBUTION_V1,
    ACCOUNT_PROFILES_V1,
    RESOURCE_PRESSURE_V1,
    WORKTREE_CUSTODY_V1,
    WORKTREE_LAND_V1,
    WEB_LOGIN_COOKIE_V1,
    PREVIEW_LOOPBACK_V1,
];
/// Advertised only while this daemon owns the in-process keyferryx writer lock.
pub const VAULT_BROKER_CAPABILITY: &str = crate::vault::VAULT_BROKER_CAPABILITY;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedLocalSplit {
    pub identity: SplitIdentity,
    pub workspace_id: String,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: String,
    pub shell: Option<String>,
    pub cols: u16,
    pub rows: u16,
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

/// Daemon uses u64; Tauri uses SplitOperationResult<String>, preserving descriptor fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SplitOperationResult<Epoch = u64> {
    Absent {
        can_create: bool,
    },
    Pending {
        cancel_requested: bool,
    },
    Created {
        session_id: String,
        daemon_epoch: Epoch,
        session: Box<DaemonSessionDetails>,
        ownership: SplitOwnership,
    },
    Cancelled,
    Exited,
    Failed {
        error: crate::ipc::IpcError,
        no_child: SplitNoChild,
    },
    Unknown {
        reason: SplitUnknownReason,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SplitOperationRequest {
    Prepare {
        request_id: String,
        request: Box<crate::ipc::terminal::SpawnTerminalRequest>,
        remaining_ms: u64,
    },
    Status {
        identity: SplitIdentity,
        remaining_ms: u64,
    },
    Cancel {
        identity: SplitIdentity,
        remaining_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SplitOperationResponse {
    Prepare {
        prepared: PreparedLocalSplit,
    },
    Status {
        operation: SplitOperationResult<String>,
    },
    Cancel {
        operation: SplitOperationResult<String>,
    },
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitErrorDetails {
    pub request_id: String,
    pub origin_epoch: String,
    pub stage: String,
    pub delivery: SplitDelivery,
    pub operation_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_local_split: Option<PreparedLocalSplit>,
}

/// The authoritative 7-field attach/presentation tuple connecting visual state to PTY backend:
/// (backendSessionId, incarnation, daemonEpoch, frontendSessionId, paneIdentity, bindingKey, attemptGeneration)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneAttachTuple {
    pub backend_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    pub daemon_epoch: String,
    pub frontend_session_id: String,
    pub pane_identity: String,
    pub binding_key: String,
    pub attempt_generation: u64,
}

impl PaneAttachTuple {
    pub fn is_recoverable_legacy(&self) -> bool {
        self.incarnation.is_none()
    }

    pub fn matches_presentation(&self, other: &PaneAttachTuple) -> bool {
        self.backend_session_id == other.backend_session_id
            && self.incarnation == other.incarnation
            && self.daemon_epoch == other.daemon_epoch
            && self.frontend_session_id == other.frontend_session_id
            && self.pane_identity == other.pane_identity
            && self.binding_key == other.binding_key
            && self.attempt_generation == other.attempt_generation
    }
}

/// Emitted strictly upon positive render completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanePresentationReceipt {
    pub attach_tuple: PaneAttachTuple,
    pub presented: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_time_unix_ms: Option<u64>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentProviderSessionKey {
    SessionId,
    ConversationId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentLauncher {
    Mhc,
}

/// Which store layout a provider session's record lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreSemantics {
    /// The agent's own store, named by its registry entry.
    Own,
    /// The pre-split store `mhc` wrote under omo's roots, which a `maho` pane may still use.
    OmoCompatible,
}

/// The store layout `agent`'s provider claims, read off the launcher it names.
///
/// The launcher is the only field that survives serialization, so it is what this decision can
/// consult on every path (a replayed report included). `omo` is the pre-split name of the same
/// store, so it is compatible with itself; `maho` reaches it only when `mhc` - the binary that
/// wrote there - is the one hosting the pane.
pub fn store_semantics(agent: &str, launcher: Option<AgentLauncher>) -> StoreSemantics {
    if agent == "omo" || (agent == "maho" && launcher == Some(AgentLauncher::Mhc)) {
        StoreSemantics::OmoCompatible
    } else {
        StoreSemantics::Own
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProviderSession {
    pub key: AgentProviderSessionKey,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<AgentLauncher>,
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
pub(crate) fn deserialize_lenient_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|candidate| serde_json::from_value(candidate).ok()))
}

/// An origin this build cannot name decodes to the same conservative default as an absent one.
fn deserialize_lenient_origin<'de, D>(deserializer: D) -> Result<AgentStateOrigin, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(deserialize_lenient_option(deserializer)?.unwrap_or_default())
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
    },
    /// A repository's worktree setup command, typed by the user into its settings. The daemon
    /// runs it under `/bin/sh -c` on macOS/Linux and under PowerShell on Windows, then leaves
    /// the pane in the user's shell.
    #[serde(rename_all = "camelCase")]
    SetupCommand { command: String },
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryAuthorityEvidence {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_paired_proxy: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSessionDetails {
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub running: bool,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    /// Milliseconds since the session last produced PTY output. `None` when the
    /// owning daemon has not observed any output yet (or predates this field).
    #[serde(default)]
    pub last_output_age_ms: Option<u64>,
    /// The session's process is suspended (job-control stopped on Unix). Read from the kernel
    /// on every describe, so a restarted GUI learns about a suspension it did not perform.
    /// Absent from older daemons, which decode as not suspended.
    #[serde(default)]
    pub suspended: bool,
    /// Whether the daemon's ring buffer reader is paused for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader_paused: Option<bool>,
    /// Whether the process is stopped in the OS kernel (SIGSTOP/SIGTSTP on Unix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_stopped: Option<bool>,
    /// Whether the daemon's lifecycle registry records this session as suspended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_suspended: Option<bool>,
    /// Attribution for process suspension ("unknown" in Task 2, verified in Task 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension_source: Option<String>,
    /// Stable lifetime PTY incarnation string separate from owner daemonEpoch.
    /// Absent from older daemons, which decode as None (recoverable-unconfirmed legacy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    /// Optional affirmative exit or recovery authority evidence.
    /// Absent from older daemons, which decode as None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_authority: Option<RecoveryAuthorityEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_paired_proxy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// Debug counter: live attach streams on this session, split by whether they carry output.
    /// Absent from older daemons and from sessions served by a legacy peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_attachments: Option<StreamAttachmentCounts>,
}

/// Live attach streams of one session as counted by the daemon serving it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamAttachmentCounts {
    pub output: u32,
    pub control: u32,
}

pub struct DaemonSessionDetailsParams {
    pub session_id: String,
    pub workspace_id: Option<String>,
    pub worktree: Option<WorktreeIdentity>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub running: bool,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    pub last_output_age_ms: Option<u64>,
    pub suspended: bool,
}

impl DaemonSessionDetails {
    pub fn is_recoverable_legacy(&self) -> bool {
        self.incarnation.is_none()
    }

    pub fn matches_incarnation(&self, expected: &str) -> bool {
        self.incarnation.as_deref() == Some(expected)
    }

    pub fn is_affirmative_exit(&self) -> bool {
        self.recovery_authority
            .as_ref()
            .map(|a| a.status == "affirmative_exit")
            .unwrap_or(false)
    }

    pub fn is_paired_proxy_actor(&self) -> bool {
        self.is_paired_proxy.unwrap_or(false)
            || self
                .recovery_authority
                .as_ref()
                .and_then(|a| a.is_paired_proxy)
                .unwrap_or(false)
    }

    pub fn new(params: DaemonSessionDetailsParams) -> Self {
        let DaemonSessionDetailsParams {
            session_id,
            workspace_id,
            worktree,
            cwd,
            cols,
            rows,
            running,
            start_sequence,
            end_sequence,
            last_output_age_ms,
            suspended,
        } = params;
        Self {
            session_id,
            workspace_id,
            worktree,
            cwd,
            cols,
            rows,
            running,
            start_sequence,
            end_sequence,
            last_output_age_ms,
            suspended,
            reader_paused: None,
            kernel_stopped: None,
            registry_suspended: None,
            suspension_source: None,
            incarnation: None,
            recovery_authority: None,
            is_paired_proxy: None,
            generation: None,
            stream_attachments: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRemoteStatus {
    pub mode: RemoteNetworkMode,
    pub port: u16,
    pub allow_control: bool,
    pub is_running: bool,
    pub bound_address: Option<String>,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_connected: Option<bool>,
    #[serde(default, flatten)]
    pub relay_health: crate::remote::relay_client::RelayControlHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_channel_connected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_status: Option<crate::remote::server::DirectGatewayGateStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_reason: Option<String>,
    /// Insecure transport modes in effect in the daemon process (`direct`, `relay`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub insecure_modes: Vec<String>,
    /// A static relay machine token (`FERRYX_MACHINE_TOKEN`) is set in the daemon process.
    #[serde(default)]
    pub token_configured: bool,
    /// Live pairing code state; absent from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_window: Option<crate::remote::auth::PairingWindowStatus>,
    /// Origins the gateway's listeners publish for a paired device to dial without the relay;
    /// empty for a loopback-only or stopped gateway and from a daemon that predates the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub published_origins: Vec<crate::paired_host::inventory::PublishedOrigin>,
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
        requirements: Vec<ferryx_hub::goals::contract::RequirementSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<ferryx_hub::goals::GoalMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_limit: Option<u32>,
    },
    Show {
        lane_key: String,
    },
    Mode {
        lane_key: String,
        mode: ferryx_hub::goals::GoalMode,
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
        work: Box<ferryx_hub::supervisor::admission::SubmitWork>,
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
/// Automatic supervisor setup: read the shared SetupStatus, run setup, or adopt every adoptable
/// legacy lane as the owner. Gated by `supervisorSetupV1`; only `status` writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorSetupAction {
    Status,
    Run {
        #[serde(default)]
        import_memory: bool,
        #[serde(default)]
        projects: Vec<crate::hub_runtime::SetupProject>,
    },
    AdoptAll,
    /// Every supervised project with its "give my project decisions to agents" switch.
    ProjectMemory,
    /// Turns that switch on or off for one project's repository identity.
    #[serde(rename_all = "camelCase")]
    SetProjectMemory {
        repo_identity: String,
        enabled: bool,
    },
}

/// The account's supervisor bots and which one this machine hosts (`ferryx-cli supervisor bots`,
/// the desktop switcher and `/api/v1/supervisor/bots*`). Gated by `supervisorBotsV1`; these name a
/// bot of the account, never the hosted one the request is bound to.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SupervisorBotsAction {
    /// Every bot of the account with the machine holding it, and what this machine hosts.
    List,
    Create {
        name: String,
    },
    Rename {
        supervisor_id: String,
        name: String,
    },
    /// Refused `SUPERVISOR_HOSTED` while any machine hosts or holds the bot.
    Delete {
        supervisor_id: String,
    },
    /// This machine hosts `supervisor_id` instead of the bot it hosts now.
    Host {
        supervisor_id: String,
    },
    /// This machine hosts no bot.
    Unhost,
    /// `to` (a machine id, a paired host id or its label) hosts the bot and takes its lease.
    Move {
        supervisor_id: String,
        to: String,
    },
    /// The bot group a machine that hosts no bot syncs agent memory with; `None` syncs nothing.
    SyncGroup {
        #[serde(default)]
        supervisor_id: Option<String>,
    },
    /// One existing supervisor peer operation for a bot another machine holds, sent to that
    /// machine (plan per-supervisor-lease D18).
    Call {
        supervisor_id: String,
        operation: Box<crate::paired_host::client::Operation>,
    },
    /// One desktop supervisor request for a bot another machine holds (D18), answered the way a
    /// standby answers its own bot's: the result is the `DaemonResponse`, or `null` when the
    /// holder does not answer such a request for another machine.
    Forward {
        supervisor_id: String,
        request: Box<DaemonRequest>,
    },
}

impl SupervisorBotsAction {
    /// Whether the action changes the registry, this machine or the called bot.
    pub fn mutates(&self) -> bool {
        match self {
            Self::List => false,
            Self::Call { operation, .. } => {
                crate::hub_runtime::holder_link::holder_writes(operation)
            }
            Self::Forward { request, .. } => match request.as_ref() {
                DaemonRequest::SupervisorSnapshot { .. }
                | DaemonRequest::SupervisorReadV1 { .. } => false,
                DaemonRequest::SupervisorChatV1 { op, .. } => op.mutates(),
                _ => true,
            },
            _ => true,
        }
    }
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

#[cfg(test)]
mod tunnel_wire_tests {
    use super::*;
    use crate::ssh::tunnel::{TunnelFailureCode, TunnelState};
    use serde::de::DeserializeOwned;
    use serde_json::{json, Value};

    fn spec() -> Value {
        json!({
            "id": "saved-1", "label": "Database", "localPort": 5432,
            "remoteHost": "db.internal", "remotePort": 5432, "enabled": true
        })
    }

    fn identity() -> Value {
        json!({
            "hostname": "bastion.example", "username": "alice", "port": 22,
            "identityFile": "/keys/id_ed25519", "jumpHost": "jump.example", "disabled": false
        })
    }

    fn view() -> Value {
        json!({
            "specId": "saved-1", "runtimeId": "runtime-1", "label": "Database",
            "hostId": "host-1", "localPort": 5432, "remoteHost": "db.internal",
            "remotePort": 5432, "state": "failed", "since": 1234, "attempt": 1,
            "failure": "unsupported_config", "failurePiece": "config_alias"
        })
    }

    fn list() -> Value {
        let mut stopped = view();
        stopped["specId"] = json!("saved-2");
        stopped["runtimeId"] = Value::Null;
        stopped["state"] = json!("stopped");
        stopped["since"] = Value::Null;
        stopped["attempt"] = json!(0);
        stopped["failure"] = Value::Null;
        stopped["failurePiece"] = Value::Null;
        let mut stopped_spec = spec();
        stopped_spec["id"] = json!("saved-2");
        json!({
            "views": [view(), stopped],
            "definitions": [{"hostId": "host-1", "specs": [spec(), stopped_spec]}],
            "hostRevisions": [{"hostId": "host-1", "revision": 2}],
            "definitionsRevision": 3,
            "storeStatus": {
                "kind": "partial", "path": "/data/ssh_tunnels.json",
                "invalidHosts": ["broken-host"], "quarantinedPath": null
            }
        })
    }

    // Production one-shot requests/responses are newline-delimited JSON. Decode
    // the entire enum, not just an isolated payload struct, to exercise framing.
    fn round_trip<T: Serialize + DeserializeOwned>(expected: Value) -> Value {
        let decoded: T = serde_json::from_value(expected.clone()).unwrap();
        let mut frame = serde_json::to_string(&decoded).unwrap();
        frame.push('\n');
        assert_eq!(frame.lines().count(), 1);
        let received: T = serde_json::from_str(frame.strip_suffix('\n').unwrap()).unwrap();
        let actual = serde_json::to_value(received).unwrap();
        assert_eq!(actual, expected);
        actual
    }

    fn requests() -> Vec<Value> {
        vec![
            json!({"type": "sshTunnelStart", "hostId": "host-1", "spec": spec(), "hostRevision": 2}),
            json!({"type": "sshTunnelStop", "runtimeId": "runtime-1"}),
            json!({"type": "sshTunnelList"}),
            json!({"type": "sshTunnelInvalidateHost", "hostId": "host-1", "hostRevision": 3, "identity": identity()}),
            json!({"type": "sshTunnelSpecsSave", "hostId": "host-1", "specs": [spec()], "expectedRevision": 3, "force": true, "discardInvalid": true}),
            json!({"type": "sshTunnelSpecsReset"}),
            json!({"type": "sshTunnelForgetHost", "hostId": "host-1"}),
        ]
    }

    #[test]
    fn seven_request_variants_round_trip() {
        for request in requests() {
            round_trip::<DaemonRequest>(request);
        }
        round_trip::<DaemonRequest>(json!({
            "type": "sshTunnelStart", "hostId": "host-1", "specId": "saved-1", "hostRevision": 2
        }));
        // Ad-hoc clients need not invent an id before the daemon mints one.
        let mut ad_hoc = requests().remove(0);
        ad_hoc["spec"].as_object_mut().unwrap().remove("id");
        let decoded: DaemonRequest = serde_json::from_value(ad_hoc).unwrap();
        match decoded {
            DaemonRequest::SshTunnelStart { request } => {
                assert_eq!(request.spec.as_ref().unwrap().id.0, "");
                let encoded =
                    serde_json::to_value(DaemonRequest::SshTunnelStart { request }).unwrap();
                assert_eq!(encoded["spec"]["id"], "");
                round_trip::<DaemonRequest>(encoded);
            }
            other => panic!("expected tunnel start, got {other:?}"),
        }
    }

    #[test]
    fn seven_response_variants_round_trip() {
        let mut list_response = list();
        list_response["type"] = json!("sshTunnelList");
        for response in [
            json!({"type": "sshTunnelStart", "view": view(), "acceptedRevision": 2}),
            json!({"type": "sshTunnelStop", "stopped": false}),
            list_response,
            json!({"type": "sshTunnelInvalidateHost", "revision": 3}),
            json!({"type": "sshTunnelSpecsSave", "definitionsRevision": 4}),
            json!({"type": "sshTunnelSpecsReset", "quarantinedPath": "/data/ssh_tunnels.corrupt.json"}),
            json!({"type": "sshTunnelForgetHost", "removed": 1}),
        ] {
            round_trip::<DaemonResponse>(response);
        }
        // Error.details is the existing refusal carrier; client write_response
        // rebuilds IpcError with these details rather than dropping the payload.
        let details = json!({"reason": "host_revision_stale", "failureCode": "host_changed"});
        let error = round_trip::<DaemonResponse>(json!({
            "type": "error", "message": "Host changed", "code": "INVALID_ARGUMENT", "details": details
        }));
        assert_eq!(
            serde_json::to_vec(&error["details"]).unwrap(),
            serde_json::to_vec(&details).unwrap()
        );
    }

    #[test]
    fn struct_field_names_are_camel_case() {
        let start = round_trip::<DaemonRequest>(requests().remove(0));
        assert_eq!(start["hostId"], "host-1");
        assert_eq!(start["hostRevision"], 2);
        assert_eq!(start["spec"]["localPort"], 5432);
        assert_eq!(start["spec"]["remoteHost"], "db.internal");
        assert_eq!(start["spec"]["remotePort"], 5432);
        let invalidate = round_trip::<DaemonRequest>(requests().remove(3));
        assert_eq!(invalidate["identity"], identity());
        let keys: Vec<_> = invalidate["identity"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 6);
        for key in [
            "hostname",
            "username",
            "port",
            "identityFile",
            "jumpHost",
            "disabled",
        ] {
            assert!(invalidate["identity"].get(key).is_some(), "missing {key}");
        }
        let save = round_trip::<DaemonRequest>(requests().remove(4));
        assert_eq!(save["expectedRevision"], 3);
        assert_eq!(save["force"], true);
        assert_eq!(save["discardInvalid"], true);
        let list: TunnelListResponse = serde_json::from_value(list()).unwrap();
        let encoded = serde_json::to_value(list).unwrap();
        assert_eq!(encoded["hostRevisions"][0]["hostId"], "host-1");
        assert_eq!(encoded["definitionsRevision"], 3);
        for forbidden in [
            "host_id",
            "host_revision",
            "expected_revision",
            "discard_invalid",
        ] {
            assert!(save.get(forbidden).is_none());
        }
    }

    #[test]
    fn failure_code_values_are_snake_case() {
        use TunnelFailureCode::*;
        for (code, expected) in [
            (PortInUse, "port_in_use"),
            (HostUnreachable, "host_unreachable"),
            (AuthFailed, "auth_failed"),
            (HostKeyRejected, "host_key_rejected"),
            (ChannelFailed, "channel_failed"),
            (UnsupportedPlatform, "unsupported_platform"),
            (UnsupportedConfig, "unsupported_config"),
            (DaemonUnavailable, "daemon_unavailable"),
            (CredentialUnavailable, "credential_unavailable"),
            (HostChanged, "host_changed"),
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), json!(expected));
            assert_eq!(
                serde_json::from_value::<TunnelFailureCode>(json!(expected)).unwrap(),
                code
            );
        }
        for (state, expected) in [
            (TunnelState::Stopped, "stopped"),
            (TunnelState::Listening, "listening"),
            (TunnelState::Reconnecting, "reconnecting"),
            (TunnelState::Failed, "failed"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), json!(expected));
        }
    }

    #[test]
    fn capability_constant_and_protocol_version_pinned() {
        assert_eq!(SSH_TUNNEL_CAPABILITY, "sshTunnelV1");
        assert_eq!(BINARY_STREAM_CAPABILITY, "binaryStreamV1");
        assert_eq!(
            HANDSHAKE_FULL_CAPABILITIES_V1,
            "handshakeFullCapabilitiesV1"
        );
        // This base already advanced to v6 (QA v7); tunnels must NOT bump it.
        #[cfg(not(feature = "qa-protocol-bump"))]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 6);
        #[cfg(feature = "qa-protocol-bump")]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 7);
    }

    #[test]
    fn request_without_spec_or_spec_id_is_rejected() {
        for payload in [
            json!({"hostId": "host-1", "hostRevision": 2}),
            json!({"hostId": "host-1", "hostRevision": 2, "spec": spec(), "specId": "saved-1"}),
        ] {
            let error = serde_json::from_value::<TunnelStartRequest>(payload.clone()).unwrap_err();
            assert!(error.is_data());
            let mut request = payload;
            request["type"] = json!("sshTunnelStart");
            assert!(serde_json::from_value::<DaemonRequest>(request)
                .unwrap_err()
                .is_data());
        }
        // Revision absence is decoded for compatibility, then refused by dispatch.
        let request: TunnelStartRequest = serde_json::from_value(json!({
            "hostId": "host-1", "specId": "saved-1"
        }))
        .unwrap();
        assert_eq!(request.host_revision, None);
    }

    #[test]
    fn specs_save_optional_revision_is_omitted_not_null() {
        let request: DaemonRequest = serde_json::from_value(json!({
            "type": "sshTunnelSpecsSave", "hostId": "host-1", "specs": []
        }))
        .unwrap();
        match &request {
            DaemonRequest::SshTunnelSpecsSave { request } => {
                assert_eq!(request.expected_revision, None);
                assert!(!request.force);
                assert!(!request.discard_invalid);
            }
            other => panic!("expected specs save, got {other:?}"),
        }
        let encoded = serde_json::to_value(request).unwrap();
        assert!(encoded.get("expectedRevision").is_none());
        assert_eq!(encoded["force"], false);
        assert_eq!(encoded["discardInvalid"], false);
        let defaults = TunnelSpecsSaveRequest::default();
        assert!(!defaults.force);
        assert!(!defaults.discard_invalid);
        let invalidate: DaemonRequest = serde_json::from_value(json!({
            "type": "sshTunnelInvalidateHost", "hostId": "host-1", "hostRevision": 3
        }))
        .unwrap();
        match &invalidate {
            DaemonRequest::SshTunnelInvalidateHost { request } => {
                assert_eq!(request.identity, None)
            }
            other => panic!("expected invalidate host, got {other:?}"),
        }
        assert!(serde_json::to_value(invalidate)
            .unwrap()
            .get("identity")
            .is_none());
    }

    #[test]
    fn store_status_keys_serialise_as_camel_case() {
        for (kind, expected) in [
            (StoreStatusKind::Ok, "ok"),
            (StoreStatusKind::Corrupt, "corrupt"),
            (StoreStatusKind::Partial, "partial"),
            (StoreStatusKind::UnsupportedVersion, "unsupported_version"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(expected));
            assert_eq!(
                serde_json::from_value::<StoreStatusKind>(json!(expected)).unwrap(),
                kind
            );
        }
        let response: TunnelListResponse = serde_json::from_value(list()).unwrap();
        let encoded = serde_json::to_value(response).unwrap();
        assert_eq!(
            encoded["storeStatus"]["invalidHosts"],
            json!(["broken-host"])
        );
        assert_eq!(encoded["storeStatus"]["quarantinedPath"], Value::Null);
        assert!(encoded.get("store_status").is_none());
        assert!(encoded["storeStatus"].get("invalid_hosts").is_none());
        assert!(encoded["storeStatus"].get("quarantined_path").is_none());
        assert_eq!(encoded["views"][0]["failurePiece"], "config_alias");
        assert!(encoded["views"][0].get("failure_piece").is_none());
    }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DaemonRequest {
    // Todo 3 owns variants and wire names; Todo 4 adds client methods, Todo 7 dispatch.
    #[serde(rename_all = "camelCase")]
    SshTunnelStart {
        #[serde(flatten)]
        request: TunnelStartRequest,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelStop {
        #[serde(flatten)]
        request: TunnelStopRequest,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelInvalidateHost {
        #[serde(flatten)]
        request: TunnelInvalidateHostRequest,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelSpecsSave {
        #[serde(flatten)]
        request: TunnelSpecsSaveRequest,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelForgetHost {
        #[serde(flatten)]
        request: TunnelForgetHostRequest,
    },
    SshTunnelList,
    SshTunnelSpecsReset,

    #[serde(rename_all = "camelCase")]
    SshPassword {
        host: crate::ssh::SshHost,
        password: Option<crate::ssh::password::Password>,
    },
    #[serde(rename_all = "camelCase")]
    Handshake {
        version: u32,
        /// Per-boot bearer token the loopback transport checks on the first frame before it
        /// dispatches anything. Unix authenticates by socket ownership and mode, so it stays
        /// absent there; a client that presents none is rejected by a token-enforcing daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    Ping,
    #[serde(rename_all = "camelCase")]
    MachineSessionDetail {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    MachineSessionMetadata {
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        report: AgentStateReport,
    },
    MachineGateway,
    #[serde(rename_all = "camelCase")]
    MachineMetadataSubscribe {
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
    },

    #[serde(rename_all = "camelCase")]
    SyncDesktopLocalProjects {
        projects: Vec<crate::remote::workspace_catalog::DesktopLocalProject>,
    },
    /// Every workspace in this daemon's catalog with its root (read-only).
    ListCatalogProjects,
    /// The desktop's rendered sidebar model (opaque JSON, schemaVersion 1).
    SyncDesktopSidebar {
        model: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    RegisterWorkspace {
        workspace_id: String,
        repo_root: String,
    },
    #[serde(rename_all = "camelCase")]
    UnregisterWorkspace {
        workspace_id: String,
    },
    /// Ends every session of a workspace and forgets its layout, keeping its catalog row. A
    /// failure answers `Error` with code [`CLOSE_WORKSPACE_SESSIONS_FAILED`]; an older daemon
    /// answers a code-less "Malformed request".
    #[serde(rename_all = "camelCase")]
    CloseWorkspaceSessions {
        workspace_id: String,
    },
    /// Reads one workspace's layout document, parking until it is newer than `after_revision`
    /// when that is set (long-poll). `worktree_key` selects one worktree bucket of the workspace;
    /// absent is the workspace-level document a legacy publisher writes.
    #[serde(rename_all = "camelCase")]
    LayoutGet {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_revision: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    LayoutPut {
        workspace_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_key: Option<String>,
        base_revision: u64,
        tabs: Vec<crate::remote::machine_protocol::SharedTab>,
    },
    #[serde(rename_all = "camelCase")]
    CreateWorktree {
        workspace_id: String,
        worktree: WorktreeIdentity,
        base_ref: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    DeleteWorktree {
        workspace_id: String,
        worktree: WorktreeIdentity,
        delete_branch: bool,
        #[serde(default)]
        destructive: bool,
    },
    #[serde(rename_all = "camelCase")]
    Spawn {
        client_request_id: String,
        workspace_id: String,
        worktree: Option<WorktreeIdentity>,
        cwd: Option<String>,
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        startup: Option<TerminalStartup>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_split: Option<LocalSplitEnvelope>,
        /// GUI-minted session id (canonical UUID) so the pane can mount before the
        /// daemon replies. Older daemons ignore it; callers always adopt the id in
        /// `SpawnOk.session_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    SpawnOperationStatus {
        client_request_id: String,
        origin_epoch: u64,
        expires_at_unix_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    CancelSpawnOperation {
        client_request_id: String,
        origin_epoch: u64,
        expires_at_unix_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    Write {
        session_id: String,
        #[serde(with = "base64_serde")]
        data: Vec<u8>,
    },
    #[serde(rename_all = "camelCase")]
    BeginPaste {
        session_id: String,
    },
    /// One chunk of an identified paste. Every chunk of one paste carries the same `paste_id`,
    /// so `CancelPaste` stops the chunk in flight and refuses every later one. Ordinary `Write`
    /// input never consults the paste registry.
    #[serde(rename_all = "camelCase")]
    PasteWrite {
        session_id: String,
        paste_id: String,
        #[serde(with = "base64_serde")]
        data: Vec<u8>,
        #[serde(default)]
        final_chunk: bool,
    },
    #[serde(rename_all = "camelCase")]
    CancelPaste {
        session_id: String,
        paste_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Resize {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    #[serde(rename_all = "camelCase")]
    Signal {
        session_id: String,
        signal: TerminalSignal,
    },
    #[serde(rename_all = "camelCase")]
    Close {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Hibernate {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Suspend {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Resume {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    RetryRemoteSession {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    RemoteSessionDetails {
        session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaCreateRemoteSession {
        config: crate::terminal::remote::RemoteSessionConfig,
        params: crate::ssh::bridge::SpawnParams,
        client_request_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerMutation {
        session_id: String,
        operation: String,
        generation: Option<u64>,
        #[serde(default, with = "base64_serde")]
        data: Vec<u8>,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerAudit {
        session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerWaitState {
        session_id: String,
        state: crate::terminal::remote::RemoteConnectionState,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerWaitRefusals {
        session_id: String,
        count: u32,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerReleaseFaultRoute {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    DetectManualSsh {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    RemoteWrite {
        session_id: String,
        generation: u64,
        #[serde(with = "base64_serde")]
        data: Vec<u8>,
    },
    #[serde(rename_all = "camelCase")]
    RemoteResize {
        session_id: String,
        generation: u64,
        cols: u16,
        rows: u16,
    },
    ListSessions,
    ListSessionSummaries,
    /// Read-only live identity of every session: local PTY child pid and start time,
    /// host-scoped remote pid, reader and connection state. ListSessions is unchanged.
    DescribeLiveSessions,
    /// Direct-path telemetry of this daemon (`ferryx-cli direct status`). An older daemon answers
    /// an untyped "Malformed request", which the CLI reports as `daemon_too_old`.
    DirectPathStatus,
    #[serde(rename_all = "camelCase")]
    DescribeSession {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    DiscoverAgentSession {
        session_id: String,
        agent_type: String,
    },
    #[serde(rename_all = "camelCase")]
    ResetAgentState {
        session_id: String,
    },
    /// The user saw the session (a desktop pane gained focus, a phone opened it): drop its
    /// OSC 7501 `done`/`error` outcome. A daemon older than this request answers it as malformed.
    #[serde(rename_all = "camelCase")]
    AcknowledgeAgentOutcome {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_episode: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Attach {
        session_id: String,
        after_sequence: Option<u64>,
        /// Stream every non-output event (exit, remote status, gaps, agent state) and no `Output`
        /// frames. Only sent to a daemon advertising [`CONTROL_STREAM_CAPABILITY`]; an older daemon
        /// ignores the field and streams output as before. Omitted from the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        control_only: bool,
        /// Ask for binary stream frames after `AttachOk`. Honoured only when the answer carries
        /// `binaryOutput: true` ([`BINARY_STREAM_CAPABILITY`]); an older daemon ignores the field.
        /// Omitted from the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        binary_output: bool,
        /// Caller runs a native VT emulator that answers live terminal queries (DSR/CPR, DA, etc.).
        /// While at least one such attach is active, the daemon's screen mirror suppresses general
        /// VT query replies and hands live query ownership to the native surface. Omitted when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        handles_vt_queries: bool,
        /// Send the history once: `AttachOk` and every `replayGap` frame leave the flat
        /// `history` empty when their segments tile it, and the client rebuilds it with
        /// [`restore_segmented_history`]. An older daemon ignores the field and sends both.
        /// Omitted from the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        history_as_segments: bool,
    },
    #[serde(rename_all = "camelCase")]
    SaveSession {
        session: PersistedWorkspaceSession,
    },
    LoadSession,
    ClearSession,
    RemoteGetStatus,
    GetCapabilities,
    /// Reads the daemon-held agent-state integration setting.
    GetAgentIntegration,
    /// Turns the agent-state integration on or off; panes spawned afterwards follow it.
    #[serde(rename_all = "camelCase")]
    SetAgentIntegration {
        enabled: bool,
    },
    /// What the supervisor drives and watches, and the input it recently typed.
    #[serde(rename_all = "camelCase")]
    SupervisorSnapshot {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Submit owner work to a chosen pane, or read a goal's dispatches. Gated by
    /// `supervisorDispatchV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorDispatch {
        request: SupervisorDispatchAction,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// A person pauses or resumes one supervised lane; the supervisor stops typing into it.
    #[serde(rename_all = "camelCase")]
    SupervisorSetPaused {
        lane_key: String,
        paused: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Hand a running pane to the supervisor as one observed goal: the goal watches the pane the
    /// owner already runs and nothing is typed into it. `instruction` is the owner's own words for
    /// the work the goal continues; a shell and a pane the hub dispatched itself are refused.
    #[serde(rename_all = "camelCase")]
    SupervisorHandOver {
        host_id: String,
        session_id: String,
        instruction: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Show or steer one lane's goal contract. Gated by `supervisorGoalV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorGoal {
        request: SupervisorGoalAction,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Read or consult the retained mhc supervisor engine. Gated by `supervisorEngineV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorEngine {
        request: SupervisorEngineAction,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// The hosted bot's chat token changes: `sha256` is the hash of a token about to be saved
    /// (the daemon claims it at the relay), `None` says one was removed. Never the token.
    #[serde(rename_all = "camelCase")]
    SupervisorChatToken {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Move the supervisor to this machine (`ferryx hub move-here`, the desktop move button).
    /// `force` takes over from an unreachable holder whose last checkpoint this machine lacks.
    /// `replace_local` (the owner's `--replace-local`) archives and replaces a local
    /// supervisor with another identity; without it that move is refused.
    #[serde(rename_all = "camelCase")]
    SupervisorMoveHere {
        #[serde(default)]
        force: bool,
        #[serde(default)]
        replace_local: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// One unified supervisor request envelope `{requestId, projectId?, goalId?,
    /// expectedRevision?, action, payload}`, served by the hub's shared request service.
    /// Gated by `supervisorRequestV1`. The actor is server-derived; `cli` only says whether
    /// the owner's CLI or desktop sent it, and `mcp` that the CLI forwarded it for
    /// `ferryx-cli mcp` (recorded as the `mcp` adapter). `mcp` is omitted when false, so the
    /// wire is unchanged for every other sender; a daemon that predates it ignores it and
    /// records `cli`.
    #[serde(rename = "supervisorRequestV1", rename_all = "camelCase")]
    SupervisorRequestV1 {
        envelope: serde_json::Value,
        #[serde(default)]
        cli: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mcp: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Desktop lane lifecycle surface, using the hub's shared wire contract.
    #[serde(rename_all = "camelCase")]
    LaneLifecycle {
        operation: String,
        body: serde_json::Value,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// A read-only unified supervisor view (conversation page or memory receipts), served by
    /// the same hub service as the remote `GET /api/v1/supervisor/*` routes.
    #[serde(rename = "supervisorReadV1", rename_all = "camelCase")]
    SupervisorReadV1 {
        request: SupervisorReadAction,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// One owner message from the panel composer, answered by the supervisor on the `app`
    /// channel; both are stored in the app transcript. Gated by `supervisorConverseV1`.
    #[serde(rename = "supervisorConverseV1", rename_all = "camelCase")]
    SupervisorConverseV1 {
        text: String,
        #[serde(default)]
        mentions: Vec<String>,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question_id: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// One supervisor chat op (`ferryx_hub::supervisor_chat::ops::ChatOp`), run on the holder,
    /// forwarded there from a standby, or queued in a standby's outbox. Gated by
    /// [`SUPERVISOR_CHAT_CAPABILITY`]; additive, so no protocol version bump.
    #[serde(rename = "supervisorChatV1", rename_all = "camelCase")]
    SupervisorChatV1 {
        op: ferryx_hub::supervisor_chat::ops::ChatOp,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Automatic supervisor setup. Gated by `supervisorSetupV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorSetup {
        request: SupervisorSetupAction,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Host load and per-session process cost, sampled by the daemon on demand.
    ResourceUsage,
    /// Compat for GUIs before mobile-standalone-diff-removal: terminal turns are no longer
    /// snapshotted, so the daemon always answers an empty `TurnSourcesOk`. Remove at the next
    /// DAEMON_PROTOCOL_VERSION bump.
    #[serde(rename_all = "camelCase")]
    TurnSources {
        worktree_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// The owner's project decisions for a new agent session working in `cwd` (the local hook
    /// reporter asks on SessionStart). Empty when the project's switch is off, nothing applies,
    /// or the hub is not open here. Gated by `agentMemoryBlockV1`. `session_id` is the asking pane's
    /// `FERRYX_SESSION_ID`, left out of the project picture's session list; an older hook sends
    /// none, and then no session is left out.
    #[serde(rename_all = "camelCase")]
    AgentMemoryBlock {
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// The prompt an agent pane is asking right now, read from its reconstructed screen.
    /// `registry_id` names the pane's agent when the caller knows it; otherwise the daemon
    /// identifies it the way agent control does. Gated by `agentPromptV1`.
    #[serde(rename_all = "camelCase")]
    AgentPromptGet {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry_id: Option<String>,
    },
    /// Answer the prompt read by `AgentPromptGet`. The screen is re-read and an answer whose
    /// revision or prompt no longer matches is refused with nothing typed.
    #[serde(rename_all = "camelCase")]
    AgentPromptAnswer {
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        answer: AgentPromptAnswerInput,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registry_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    AgentPromptResolveAmbiguous {
        session_id: String,
        prompt_id: String,
        screen_revision: String,
    },
    PairedHostList,
    /// Gated by `pairedHostReachabilityV1`; an older daemon never receives it.
    PairedHostReachabilityList,
    /// Gated by `pairedHostPlatformV1`; an older daemon never receives it.
    PairedHostPlatformList,
    /// Gated by `pairedHostRouteV1`; an older daemon never receives it.
    PairedHostRouteList,
    PairedTerminalReattach {
        descriptor: crate::terminal::paired_daemon::Descriptor,
    },
    PairedTerminalDetach {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    RetryPairedSession {
        backend_session_id: String,
        daemon_epoch: String,
        incarnation: String,
    },
    PairedRecoveryOutcome {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedOwnerAudit {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedOwnerWaitState {
        backend_session_id: String,
        state: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedOwnerRetry {
        backend_session_id: String,
        daemon_epoch: String,
        incarnation: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedDropLoopbackTransport {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedCancelPendingDial {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedRouteReceipt {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedColdDescriptor {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedDialAudit {
        backend_session_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedMutation {
        backend_session_id: String,
        daemon_epoch: String,
        incarnation: String,
        generation: u64,
        operation: String,
        intent_id: String,
        #[serde(default, with = "base64_serde")]
        data: Vec<u8>,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedHostDeliveryArmFence {
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        device_id: String,
        generation: crate::scoped_contracts::Epoch,
        expected_write_multiplicity: Option<usize>,
        expected_signal_multiplicity: Option<usize>,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedHostDeliverySealFence {
        fence_id: String,
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedHostDeliveryAudit {
        target: crate::remote::machine_protocol::RemoteTerminalTarget,
        fence_id: String,
    },
    #[serde(rename_all = "camelCase")]
    PairedTerminalDescriptor {
        session_id: String,
    },
    PairedHostOperation {
        request: crate::paired_host::client::OperationRequest,
    },
    #[serde(rename_all = "camelCase")]
    PairedExecAttach {
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
    },
    #[serde(rename_all = "camelCase")]
    PairedTcpForwardAttach {
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
        remote_host: String,
        remote_port: u16,
    },
    #[serde(rename_all = "camelCase")]
    PairedSshAttach {
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
    },
    PairedHostRead {
        request: crate::paired_host::inventory::MigrationReceipt,
    },
    /// Probes an SSH host and pairs with the Ferryx daemon it runs (`ssh::daemon_route`).
    PairedHostSshRoute {
        host: crate::ssh::SshHost,
    },
    /// The install phase `ssh::daemon_route` is in for an SSH host, if it is installing Ferryx.
    #[serde(rename_all = "camelCase")]
    SshInstallProgress {
        host_id: String,
    },
    PairedHostPair {
        request: crate::paired_host::service::PairRequest,
    },
    PairedHostMigrateLegacy {
        request: crate::paired_host::service::MigrationRequest,
    },
    PairedHostRedeemGrant {
        request: crate::paired_host::service::RedeemGrantRequest,
    },
    PairedHostClientAttachKey,
    PairedHostReconcile,
    /// The desktop's account session, handed to the daemon so signing in *is* the connection.
    /// `session_token: None` is sign-out: the credential is forgotten and nothing is paired.
    #[serde(rename_all = "camelCase")]
    PairedHostAdoptAccountSession {
        account_origin: String,
        session_token: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    PairedHostForget {
        host_id: String,
        expected_generation: crate::scoped_contracts::Epoch,
    },
    #[serde(rename_all = "camelCase")]
    PairedHostRevoke {
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
    },
    /// Separate variant: an old daemon rejects machine issuance instead of
    /// ignoring an unknown scope field and accidentally issuing a mirror PIN.
    RemoteCreateMachinePairingCode,
    /// Owner socket only: a machine grant for the SSH login that ran `ferryx-cli remote
    /// ssh-grant`, bound to that client's attach key (`AuthManager::issue_ssh_login_grant`).
    #[serde(rename_all = "camelCase")]
    RemoteIssueSshGrant {
        attach_public_key: String,
    },
    RemoteAllocateAttachSession,
    #[serde(rename_all = "camelCase")]
    RemoteConfigure {
        config: RemoteGatewayConfig,
    },
    #[serde(rename_all = "camelCase")]
    RemoteCreatePairingCode {
        permission: Option<DevicePermission>,
    },
    RemoteListDevices,
    #[serde(rename_all = "camelCase")]
    RemoteRevokeDevice {
        device_id: String,
    },
    /// Owner-only role change for a paired device; only the desktop sends it.
    #[serde(rename_all = "camelCase")]
    RemoteSetDevicePermission {
        device_id: String,
        permission: DevicePermission,
    },
    #[serde(rename_all = "camelCase")]
    RemoteSetActiveSelection {
        selection: Option<RemoteActiveDesktopSelection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh_store_path: Option<PathBuf>,
    },
    RemoteGetActiveSelection,
    /// The desktop window's native focus. Phone pushes are held while it is focused.
    #[serde(rename_all = "camelCase")]
    RemoteSetWindowFocused {
        focused: bool,
    },
    /// Hints whether a session currently has a visible desktop viewport. When false and no
    /// other active viewer is attached, remote SSH sessions downgrade to low-frequency
    /// coalesced background polling so hidden tabs cannot saturate narrow links.
    #[serde(rename_all = "camelCase")]
    SetSessionVisibility {
        session_id: String,
        visible: bool,
    },
    /// Mutes or unmutes phone push for one session; the panel still lists it.
    #[serde(rename_all = "camelCase")]
    SessionMute {
        session_ref: String,
        muted: bool,
    },
    /// Turns this connection into a one-way stream of desktop-directed remote
    /// events. Without it the gateway (which lives in the daemon) has no way to
    /// reach the GUI, so remote-issued selections are silently dropped.
    SubscribeRemoteEvents,
    #[serde(rename_all = "camelCase")]
    UpgradeBinary {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_binary_path: Option<String>,
    },
    PrepareHandover,
    #[serde(rename_all = "camelCase")]
    TransferSessions {
        handover_socket_path: String,
    },
    #[serde(rename_all = "camelCase")]
    CommitHandover {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        legacy_socket_path: Option<String>,
    },
    AbortHandover,
    /// Cooperatively releases local ownership of a retained SSH or paired session on a
    /// draining predecessor daemon without killing the remote PTY, so the successor can
    /// reattach it and let the predecessor retire promptly.
    #[serde(rename_all = "camelCase")]
    ReleaseRetainedSession {
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    UploadClipboardImage {
        file_name: String,
        #[serde(with = "base64_serde")]
        data: Vec<u8>,
    },
    /// One mail UI method (`method` with its positional `args` array), served by the
    /// daemon-owned mail backend. Local owner socket only. Gated by `mailV1`. Methods that
    /// send as the owner, export or use secret keys, or change accounts, settings or rules are
    /// refused to a process inside a Ferryx pane with `MAIL_OWNER_ONLY`
    /// (`mail_service::owner_only_reason`). An identical send retried while the first is
    /// running, or within 10 minutes of its delivery, gets the first send's answer.
    #[serde(rename_all = "camelCase")]
    Mail {
        method: String,
        args: serde_json::Value,
    },
    /// Streams the mail backend's events (new mail, accounts changed, re-authentication
    /// required, scheduler, sync, dead-lettered mutations) as `DaemonStreamMessage::Mail` frames
    /// until the client disconnects. A client skips a frame whose event kind it does not know.
    /// Local owner socket only. Gated by `mailV1`.
    SubscribeMail,
    #[serde(rename_all = "camelCase")]
    SubscribeGrid {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    /// Reports whether the local mail store exists on disk and whether it is currently open,
    /// without creating `mail.db` or prompting the OS keystore. Local owner socket only.
    MailStatus,
    /// Passively subscribes to mail events: opens an existing `mail.db` if present, otherwise
    /// waits silently without creating `mail.db` or prompting the OS keystore until mail opens.
    /// Local owner socket only. Gated by `mailV1`.
    SubscribeMailPassive,
    /// One-time import of a decrypted Maho Mail store before this machine's mail store exists.
    /// Local owner socket only, never from inside a Ferryx pane. Gated by `mailV1`.
    /// `plain_copy` must be the CLI's `ferryx-maho-import-*/plain.db` temporary copy; any other
    /// path is refused (`INVALID_PATH`) before it is read or removed.
    #[serde(rename_all = "camelCase")]
    MailImportLegacy {
        plain_copy: std::path::PathBuf,
        #[serde(with = "base64_serde")]
        legacy_key: Vec<u8>,
    },
    #[serde(rename_all = "camelCase")]
    SubscribeDag {
        workspace_id: String,
        project_path: String,
        /// Present for a paired workspace. When set, the daemon streams from the
        /// authenticated remote host instead of scanning `project_path` locally.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paired: Option<PairedDagBinding>,
    },
    #[serde(rename_all = "camelCase")]
    UnsubscribeDag {
        workspace_id: String,
        project_path: String,
    },
    /// Read-only broker readiness. Safe for any client; carries no secret material.
    VaultStatusV1,
    /// Opaque owner operation, dispatched only through the broker's presence check.
    #[serde(rename_all = "camelCase")]
    VaultOwnerV1 {
        op: serde_json::Value,
    },
    Shutdown,
    /// Agent-neutral control of one or every live session.
    ///
    /// `host_id` absent runs the operation on this daemon (`agentControlV1`). `host_id` set
    /// forwards it to that paired host (`agentControlRemoteV1`). Older peers omit the field.
    ///
    /// `supervisor_fence` and `supervisor_account` mark a supervisor request: the executing
    /// daemon refuses a fence below the highest it has seen for that account
    /// (`STALE_SUPERVISOR_FENCE`) and raises its maximum on a higher one. Requests without them
    /// (manual, user, older hubs) are never fenced. Older peers omit both. `supervisor_id` is
    /// the bot whose lease issued the fence; absent = `default` (fences are per bot).
    #[serde(rename_all = "camelCase")]
    AgentControl {
        request: crate::agent_control::AgentControlOp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_fence: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_account: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_optional_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// The Settings card: the agent-control switch, excluded devices and the newest audit lines.
    AgentControlSettingsGet,
    /// One browser command, run either on this machine's browser backend or on a paired host.
    /// `host_id` absent means local. The host's own backend applies the same closed command
    /// whitelist, `eval` refusal, and driver-lease guard a remote UI client meets.
    #[serde(rename_all = "camelCase")]
    Browser {
        browser_id: String,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        document_generation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_instance_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop_epoch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_epoch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_id: Option<String>,
    },
    /// Reads a paired host's advertised capabilities (`GET /api/v1/capabilities`).
    ///
    /// This is how a caller learns what a host can actually do before asking it, so an
    /// unsupported resource is refused with `TARGET_UNSUPPORTED` instead of failing remotely.
    #[serde(rename_all = "camelCase")]
    HostCapabilities {
        host_id: String,
    },
    /// Save the agent-control switch and excluded devices to `agent-control.json`.
    #[serde(rename_all = "camelCase")]
    AgentControlSettingsSet {
        enabled: bool,
        #[serde(default)]
        excluded_device_ids: Vec<String>,
    },
    /// One-step owner enablement: agent control on, only the owner's own paired machine Control
    /// devices admitted. Gated by `supervisorControlV1`.
    AgentControlEnableOwner,
    /// The owner pauses or resumes every supervisor action (the hub-wide flag, not one lane).
    /// Never goes through the engine. Gated by `supervisorControlV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorGlobalPause {
        paused: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Read the persisted supervisor settings, or with `enabled` set the owner turns the
    /// supervisor on or off first. Gated by `supervisorControlV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorSettings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Undo one action-log entry through its undo handle. Gated by `supervisorControlV1`.
    #[serde(rename_all = "camelCase")]
    SupervisorActionUndo {
        id: i64,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// Manage the account's supervisor bots from this machine's owner socket. Changes are
    /// owner-gated: a process inside a pane is refused. Answered `SupervisorControlOk`.
    #[serde(rename_all = "camelCase")]
    SupervisorBots {
        request: SupervisorBotsAction,
    },
    /// Start the stopped hub in this daemon, as `ferryx hub start` does on the unix control
    /// socket: the desktop's Turn on where there is no control socket (Windows). Starting clears
    /// the owner's Stop, so it is owner-gated: a process inside a pane is refused. Answered `SupervisorControlOk {result: {started}}`. An older daemon
    /// answers an untyped "Malformed request" and the desktop keeps its control-socket path.
    #[serde(rename_all = "camelCase")]
    SupervisorHubStart {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::agent_control::fence::deserialize_present_supervisor_id"
        )]
        supervisor_id: Option<String>,
    },
    /// The remote desktop host's settings and live state. Gated by `remoteDesktopV1`.
    RemoteDesktopHostGet,
    /// Turns the remote desktop host on or off and sets its input/clipboard policy.
    #[serde(rename_all = "camelCase")]
    RemoteDesktopHostSet {
        enabled: bool,
        allow_input: bool,
        allow_clipboard: bool,
    },
    /// Answers a pending remote desktop consent prompt.
    #[serde(rename_all = "camelCase")]
    RemoteDesktopHostRespond {
        request_id: String,
        approve: bool,
    },
    /// Mints a local loopback remote desktop pairing for an authenticated SSH `rd-bridge` session.
    #[serde(rename_all = "camelCase")]
    RemoteDesktopLocalPair {
        device_name: String,
    },
    ReferenceChatIdentity,
    #[serde(rename_all = "camelCase")]
    ReferenceChat {
        request: DesktopReferenceChatRequest,
    },
    /// Stages or removes a chat attachment for a pane this daemon proxies for a paired host, on
    /// the host that owns the pane's session. Answered with [`DaemonResponse::ReferenceChatFileOk`].
    #[serde(rename_all = "camelCase")]
    ReferenceChatFile {
        session_id: String,
        op: ReferenceChatFileOp,
    },
    /// One Structured Chat op for a session that runs on a paired host, forwarded to that host's
    /// own route. Answered with [`DaemonResponse::StructuredChatForwardOk`].
    #[serde(rename_all = "camelCase")]
    StructuredChatForward {
        route: StructuredChatRoute,
        request: crate::structured_chat::StructuredChatRequest,
    },
    /// The agent guard rules in effect. Gated by [`AGENT_GUARD_V1`].
    #[serde(rename_all = "camelCase")]
    AgentGuardRulesGet {
        request: AgentGuardRulesGetReq,
    },
    /// Replaces the host-wide agent guard rules (compare-and-set on the revision).
    #[serde(rename_all = "camelCase")]
    AgentGuardRulesSet {
        request: AgentGuardRulesSetReq,
    },
    /// Names the session that wrote a commit. Gated by [`COMMIT_ATTRIBUTION_V1`].
    #[serde(rename_all = "camelCase")]
    CommitOwnerResolve {
        request: CommitOwnerResolveReq,
    },
    /// Searches the indexed agent history of every provider. Gated by [`HISTORY_SEARCH_V1`].
    #[serde(rename_all = "camelCase")]
    HistorySearchCrossProvider {
        request: HistorySearchCrossProviderReq,
    },
    /// Takes or renews a workload window lease. Gated by [`RESOURCE_PRESSURE_V1`].
    #[serde(rename_all = "camelCase")]
    WorkloadWindowAcquire {
        request: WorkloadWindowAcquireReq,
    },
    /// Gives a workload window lease back.
    #[serde(rename_all = "camelCase")]
    WorkloadWindowRelease {
        request: WorkloadWindowReleaseReq,
    },
    /// Lists provider account profiles. Gated by [`ACCOUNT_PROFILES_V1`].
    #[serde(rename_all = "camelCase")]
    AccountProfilesList {
        request: AccountProfilesListReq,
    },
    #[serde(rename_all = "camelCase")]
    AccountProfilesUpsert {
        request: AccountProfilesUpsertReq,
    },
    #[serde(rename_all = "camelCase")]
    AccountProfilesDelete {
        request: AccountProfilesDeleteReq,
    },
    #[serde(rename_all = "camelCase")]
    AccountProfilesSetChain {
        request: AccountProfilesSetChainReq,
    },
    /// The input fence the host holds for one sequenced input stream. Gated by [`INPUT_ACK_V1`].
    #[serde(rename_all = "camelCase")]
    TerminalInputAckSnapshot {
        key: crate::remote::input_ack::InputStreamKey,
    },
}

/// The allowlist: files, control, screen and payload kinds do not deserialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DesktopReferenceChatKind {
    History,
    Prompt,
    Submit,
    Stop,
    Answer,
}

impl DesktopReferenceChatKind {
    pub fn is_read(self) -> bool {
        matches!(self, Self::History | Self::Prompt)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopReferenceChatRequest {
    pub kind: DesktopReferenceChatKind,
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_desktop_reference_target")]
    pub target: crate::remote::reference_chat::types::ReferenceTargetRef,
    #[serde(default)]
    pub registry_id: Option<String>,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Accepts the frontend's nested `{target, providerSessionId}` and the flattened Rust wire.
fn deserialize_desktop_reference_target<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<crate::remote::reference_chat::types::ReferenceTargetRef, D::Error> {
    use crate::remote::reference_chat::types::ReferenceTargetRef;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Nested {
        target: crate::scoped_contracts::TargetRef,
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

/// Which paired host a forwarded Structured Chat op goes to.
///
/// `Pane` names a proxy pane and is accepted only for `openForPane`: the host comes from this
/// daemon's descriptor for the pane, once, when the session opens. Every later op names the
/// `Host` the open answered, so a session stays drivable after its terminal pane exits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StructuredChatRoute {
    #[serde(rename_all = "camelCase")]
    Pane { backend_session_id: String },
    #[serde(rename_all = "camelCase")]
    Host { host_id: String },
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
    pub generation: crate::scoped_contracts::Epoch,
    pub remote_workspace_id: String,
}

impl DaemonRequest {
    /// A request that changes what the supervisor may do or undoes what it did. The daemon
    /// refuses it from a process running inside a Ferryx pane: a worker agent must not turn the
    /// supervisor on, start its stopped hub, resume it, widen agent control or undo its log.
    pub fn is_owner_supervisor_control(&self) -> bool {
        match self {
            Self::SupervisorGlobalPause { .. }
            | Self::SupervisorActionUndo { .. }
            | Self::SupervisorHubStart { .. }
            | Self::AgentControlEnableOwner
            | Self::VaultOwnerV1 { .. }
            | Self::SupervisorHandOver { .. }
            // A pane's agent must not rewrite the guard that judges it, nor the accounts it runs as.
            | Self::AgentGuardRulesSet { .. }
            | Self::AccountProfilesUpsert { .. }
            | Self::AccountProfilesDelete { .. }
            | Self::AccountProfilesSetChain { .. } => true,
            Self::SupervisorSettings { enabled, .. } => enabled.is_some(),
            Self::SupervisorBots { request } => request.mutates(),
            _ => false,
        }
    }

    /// For any supervisor hub or lane-lifecycle request, returns `Some(supervisor_id)` so the
    /// daemon's entry guard validates that it targets the hosted bot (`None` for non-supervisor
    /// requests, including `AgentControl` whose `supervisor_id` is a per-pane fence).
    pub fn supervisor_bot_scope(&self) -> Option<Option<&str>> {
        match self {
            // The owner's own pane operation naming a bot (no fence): it belongs to that bot's
            // machine. A fenced request keeps `supervisorId`'s per-pane meaning instead.
            Self::AgentControl {
                supervisor_id: Some(supervisor_id),
                supervisor_fence: None,
                supervisor_account: None,
                ..
            } => Some(Some(supervisor_id.as_str())),
            Self::SupervisorSnapshot { supervisor_id }
            | Self::SupervisorDispatch { supervisor_id, .. }
            | Self::SupervisorSetPaused { supervisor_id, .. }
            | Self::SupervisorHandOver { supervisor_id, .. }
            | Self::SupervisorGoal { supervisor_id, .. }
            | Self::SupervisorEngine { supervisor_id, .. }
            | Self::SupervisorChatToken { supervisor_id, .. }
            | Self::SupervisorMoveHere { supervisor_id, .. }
            | Self::SupervisorRequestV1 { supervisor_id, .. }
            | Self::LaneLifecycle { supervisor_id, .. }
            | Self::SupervisorReadV1 { supervisor_id, .. }
            | Self::SupervisorConverseV1 { supervisor_id, .. }
            | Self::SupervisorChatV1 { supervisor_id, .. }
            | Self::SupervisorSetup { supervisor_id, .. }
            | Self::SupervisorGlobalPause { supervisor_id, .. }
            | Self::SupervisorSettings { supervisor_id, .. }
            | Self::SupervisorActionUndo { supervisor_id, .. }
            | Self::SupervisorHubStart { supervisor_id } => Some(supervisor_id.as_deref()),
            _ => None,
        }
    }

    /// Explicit `supervisorId` carried by this request, if any (supervisor hub requests and
    /// `AgentControl`). Used by `DaemonClient` to strip `"default"` or refuse non-default
    /// against daemons lacking `supervisorBotsV1`.
    pub fn supervisor_id(&self) -> Option<&str> {
        match self {
            Self::AgentControl { supervisor_id, .. } => supervisor_id.as_deref(),
            _ => self.supervisor_bot_scope().flatten(),
        }
    }

    /// Replaces the `supervisorId` field on any request that carries one.
    pub fn set_supervisor_id(&mut self, next: Option<String>) {
        match self {
            Self::SupervisorSnapshot { supervisor_id }
            | Self::SupervisorDispatch { supervisor_id, .. }
            | Self::SupervisorSetPaused { supervisor_id, .. }
            | Self::SupervisorHandOver { supervisor_id, .. }
            | Self::SupervisorGoal { supervisor_id, .. }
            | Self::SupervisorEngine { supervisor_id, .. }
            | Self::SupervisorChatToken { supervisor_id, .. }
            | Self::SupervisorMoveHere { supervisor_id, .. }
            | Self::SupervisorRequestV1 { supervisor_id, .. }
            | Self::LaneLifecycle { supervisor_id, .. }
            | Self::SupervisorReadV1 { supervisor_id, .. }
            | Self::SupervisorConverseV1 { supervisor_id, .. }
            | Self::SupervisorChatV1 { supervisor_id, .. }
            | Self::SupervisorSetup { supervisor_id, .. }
            | Self::SupervisorGlobalPause { supervisor_id, .. }
            | Self::SupervisorSettings { supervisor_id, .. }
            | Self::SupervisorActionUndo { supervisor_id, .. }
            | Self::SupervisorHubStart { supervisor_id }
            | Self::AgentControl { supervisor_id, .. } => *supervisor_id = next,
            _ => {}
        }
    }
}

/// Who owns VT query replies (such as DSR/CPR, DA, DECRQM) for an attached session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VtQueryOwnership {
    /// Legacy or unspecified: the attaching native surface answers live queries and, on fresh
    /// startup, also answers queries in the initial history snapshot.
    #[default]
    Client,
    /// The daemon already answered every VT query in the attached history snapshot, and hands live
    /// query ownership to the attaching native surface from `end_sequence` onward.
    ClientLiveOnly,
    /// The PTY-owning host answers both history and live VT queries; the attaching client must keep
    /// PTY writes suppressed so it never emits duplicate replies.
    Host,
}

impl VtQueryOwnership {
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Client)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DaemonResponse {
    #[serde(rename_all = "camelCase")]
    SshTunnelStart {
        #[serde(flatten)]
        response: TunnelStartResponse,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelStop {
        #[serde(flatten)]
        response: TunnelStopResponse,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelList {
        #[serde(flatten)]
        response: TunnelListResponse,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelInvalidateHost {
        #[serde(flatten)]
        response: TunnelInvalidateHostResponse,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelSpecsSave {
        #[serde(flatten)]
        response: TunnelSpecsSaveResponse,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelSpecsReset {
        #[serde(flatten)]
        response: TunnelSpecsResetResponse,
    },
    #[serde(rename_all = "camelCase")]
    SshTunnelForgetHost {
        #[serde(flatten)]
        response: TunnelForgetHostResponse,
    },

    PairedTerminalReattachOk {
        session_id: String,
        generation: crate::scoped_contracts::Epoch,
    },
    #[serde(rename_all = "camelCase")]
    RetryPairedSessionResult {
        admitted: bool,
        owner_unavailable: bool,
        stale_tuple: bool,
        blocked: bool,
        affirmative_exit: bool,
        /// The owner's reason for blocking, so the pane can name it rather than reporting a
        /// generic identity conflict. Absent on older daemons and when nothing blocked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_code: Option<String>,
    },
    PairedRecoveryOutcomeResult {
        outcome: Option<crate::terminal::paired_runtime::PairedRecoveryOutcome>,
    },
    #[serde(rename_all = "camelCase")]
    PairedTerminalDescriptorOk {
        descriptor: Option<crate::terminal::paired_daemon::Descriptor>,
    },
    PairedHostOperationOk {
        response: crate::paired_host::client::OperationResponse,
    },
    PairedHostOperationError {
        error: crate::paired_host::client::ClientError,
    },
    PairedExecAttachOk,
    RemoteSshGrantOk {
        grant: crate::remote::auth::SshLoginGrant,
    },
    PairedTcpForwardAttachOk,
    PairedSshAttachOk,
    PairedHostListOk {
        hosts: Vec<crate::paired_host::inventory::HostView>,
    },
    PairedHostReachabilityListOk {
        entries: Vec<crate::paired_host::reachability::HostReachability>,
    },
    PairedHostPlatformListOk {
        entries: Vec<crate::paired_host::platform_view::HostPlatformView>,
    },
    PairedHostRouteListOk {
        entries: Vec<crate::paired_host::route_view::HostRoute>,
    },
    PairedHostPairOk {
        host: crate::paired_host::inventory::HostView,
    },
    PairedHostReadOk {
        host: crate::paired_host::inventory::HostView,
    },
    SshInstallProgressOk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    PairedHostReconcileOk {
        report: crate::paired_host::account_reconcile::ReconcileReport,
    },
    PairedHostMigrateLegacyOk {
        receipt: crate::paired_host::inventory::MigrationReceipt,
    },
    PairedHostForgetOk,
    #[serde(rename_all = "camelCase")]
    PairedHostClientAttachKeyOk {
        public_key: String,
    },
    #[serde(rename_all = "camelCase")]
    RemoteAttachSessionOk {
        session_id: String,
        machine_id: String,
        machine_attach_public_key: String,
        enrollment_epoch: String,
        relay_origin: String,
    },
    PairedHostError {
        error: crate::paired_host::service::ServiceError,
    },
    #[serde(rename_all = "camelCase")]
    TransferSessionsOk {
        transferred_count: usize,
        /// How many sessions the predecessor actually owned when the transfer began.
        ///
        /// `transferred_count` counts only the exports that were successfully sent, so a
        /// predecessor that fails to export a session reports a smaller number, the
        /// successor's delivery check compares that smaller number against itself and
        /// passes, and the undelivered sessions die with the predecessor's PTY fds.
        /// Older daemons do not send this field; it defaults to 0, and the successor then
        /// falls back to comparing against `transferred_count` alone.
        #[serde(default)]
        requested_count: usize,
    },
    #[serde(rename_all = "camelCase")]
    UploadClipboardImageOk {
        remote_path: String,
        byte_length: usize,
    },
    #[serde(rename_all = "camelCase")]
    HandshakeOk {
        version: u32,
        pid: u32,
        epoch: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary_mtime_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_version: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admission_time_unix_ms: Option<u64>,
    },
    Pong,
    #[serde(rename_all = "camelCase")]
    ResourceUsageOk {
        snapshot: crate::daemon::resource_usage::HostResourceSnapshot,
    },
    #[serde(rename_all = "camelCase")]
    /// Always empty; see `DaemonRequest::TurnSources`.
    TurnSourcesOk {
        sources: Vec<serde_json::Value>,
    },
    #[serde(rename_all = "camelCase")]
    AgentPromptGetOk {
        prompt: Option<AgentPromptView>,
    },
    #[serde(rename_all = "camelCase")]
    AgentPromptAnswerOk {
        receipt: crate::scoped_contracts::DeliveryReceipt,
    },
    #[serde(rename_all = "camelCase")]
    AgentPromptResolveAmbiguousOk,
    #[serde(rename_all = "camelCase")]
    ProtocolMismatch {
        expected_version: u32,
        received_version: u32,
    },
    RegisterWorkspaceOk,
    CatalogProjectsOk {
        projects: Vec<crate::remote::workspace_catalog::CatalogProject>,
    },
    SyncDesktopSidebarOk {
        revision: u64,
    },
    UnregisterWorkspaceOk,
    CloseWorkspaceSessionsOk,
    #[serde(rename_all = "camelCase")]
    LayoutOk {
        layout: crate::remote::machine_protocol::SharedLayout,
    },
    /// The caller's base revision was stale; `layout` is the stored document to rebase onto.
    #[serde(rename_all = "camelCase")]
    LayoutConflict {
        layout: crate::remote::machine_protocol::SharedLayout,
    },
    #[serde(rename_all = "camelCase")]
    CreateWorktreeOk {
        worktree: crate::worktree::Worktree,
    },
    #[serde(rename_all = "camelCase")]
    DeleteWorktreeOk {
        pruned: bool,
    },
    #[serde(rename_all = "camelCase")]
    WorktreeError {
        error: crate::ipc::IpcError,
    },
    #[serde(rename_all = "camelCase")]
    SpawnOk {
        session_id: String,
        epoch: u64,
        session: DaemonSessionDetails,
    },
    #[serde(rename_all = "camelCase")]
    SpawnOperationOk {
        operation: SplitOperationResult,
    },
    #[serde(rename_all = "camelCase")]
    AgentResumeInvalid {
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    AgentSessionConflict {
        agent_type: String,
        provider_key: AgentProviderSessionKey,
        provider_id: String,
        existing_session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    RemoteSessionDetailsOk {
        details: Option<Box<crate::terminal::remote::RemoteSessionDetails>>,
        legacy_direct_ssh: bool,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaCreateRemoteSessionOk {
        descriptor: crate::terminal::remote::RemoteSessionDescriptor,
        details: crate::terminal::remote::RemoteSessionDetails,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerAuditOk {
        events: Vec<crate::terminal::remote::TransportQaOwnerEvent>,
        details: crate::terminal::remote::RemoteSessionDetails,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerWaitStateOk {
        details: crate::terminal::remote::RemoteSessionDetails,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaRemoteOwnerWaitRefusalsOk {
        details: crate::terminal::remote::RemoteSessionDetails,
    },
    #[cfg(feature = "local-split-qa")]
    QaRemoteOwnerReleaseFaultRouteOk {
        details: crate::terminal::remote::RemoteSessionDetails,
    },
    #[serde(rename_all = "camelCase")]
    RemoteSessionError {
        failure: crate::terminal::remote::RemoteFailure,
    },
    RetryRemoteSessionOk,
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedOwnerAuditOk {
        outcome: String,
        daemon_epoch: String,
        incarnation: String,
        generation: Option<u64>,
        descriptor: Option<crate::terminal::paired_daemon::Descriptor>,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedOwnerWaitStateOk {
        outcome: String,
        generation: Option<u64>,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedOwnerRetryOk {
        result: crate::terminal::paired_runtime::RetryOwnedResult,
    },
    #[cfg(feature = "local-split-qa")]
    QaPairedRouteReceiptOk {
        receipt: crate::terminal::paired_daemon::PairedRouteReceipt,
    },
    #[cfg(feature = "local-split-qa")]
    QaPairedDialAuditOk {
        audit: crate::terminal::paired_runtime::PairedDialAudit,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedMutationOk {
        intent_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedHostDeliveryArmFenceOk {
        fence_id: String,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedHostDeliverySealFenceOk {
        fence: serde_json::Value,
    },
    #[cfg(feature = "local-split-qa")]
    #[serde(rename_all = "camelCase")]
    QaPairedHostDeliveryAuditOk {
        audit: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    MachineSessionDetailOk {
        detail: crate::remote::machine_protocol::SessionDetail,
    },
    MachineGatewayOk,
    WriteOk,
    #[serde(rename_all = "camelCase")]
    BeginPasteOk {
        paste_id: String,
    },
    /// `found` is false when no chunk of the paste had reached the daemon; the paste is then
    /// refused from its first chunk. `settled` is false only if the chunk in flight did not
    /// stop within the daemon's bound, in which case `bytes_written` is a lower bound.
    #[serde(rename_all = "camelCase")]
    CancelPasteOk {
        found: bool,
        bytes_written: u64,
        settled: bool,
    },
    ResizeOk,
    SignalOk,
    CloseOk,
    HibernateOk,
    SuspendOk,
    ResumeOk,
    #[serde(rename_all = "camelCase")]
    ListSessionsOk {
        epoch: u64,
        sessions: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    ListSessionSummariesOk {
        epoch: u64,
        sessions: Vec<SessionSummaryEntry>,
    },
    #[serde(rename_all = "camelCase")]
    DescribeLiveSessionsOk {
        epoch: u64,
        sessions: Vec<LiveSessionInfo>,
    },
    DirectPathStatusOk {
        #[serde(flatten)]
        status: crate::paired_host::direct_metrics::DirectPathStatusResponse,
    },
    #[serde(rename_all = "camelCase")]
    DescribeSessionOk {
        session: DaemonSessionDetails,
        /// Decimal owner epoch from the same description, never the gateway handshake.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_epoch: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ManualSshOk {
        ssh: Option<crate::terminal::manual_ssh::ManualSshProcess>,
    },
    #[serde(rename_all = "camelCase")]
    DiscoverAgentSessionOk {
        provider_session_id: Option<String>,
    },
    ResetAgentStateOk,
    AcknowledgeAgentOutcomeOk,
    #[serde(rename_all = "camelCase")]
    AgentControlOk {
        result: serde_json::Value,
    },
    /// One browser command's answer: `{ success, value }` as the browser backend reports it.
    #[serde(rename_all = "camelCase")]
    BrowserOk {
        result: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    HostCapabilitiesOk {
        capabilities: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    AgentControlSettingsOk {
        settings: crate::agent_control::policy::AgentControlSettings,
    },
    #[serde(rename_all = "camelCase")]
    AgentIntegrationOk {
        enabled: bool,
    },
    /// The result of a direct supervisor control (`SupervisorGlobalPause`, `SupervisorSettings`,
    /// `SupervisorActionUndo`).
    #[serde(rename_all = "camelCase")]
    SupervisorControlOk {
        result: serde_json::Value,
    },
    /// The admission outcome (`submit`) or the dispatch status (`status`).
    #[serde(rename_all = "camelCase")]
    SupervisorDispatchOk {
        result: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    SupervisorSnapshotOk {
        snapshot: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    SupervisorSetPausedOk {
        paused: bool,
    },
    /// The goal the handed-over pane became.
    #[serde(rename_all = "camelCase")]
    SupervisorHandOverOk {
        goal_id: String,
    },
    /// The supervisor snapshot after a `SupervisorGoal` action.
    #[serde(rename_all = "camelCase")]
    SupervisorGoalOk {
        snapshot: serde_json::Value,
    },
    /// The engine snapshot after a `SupervisorEngine` action.
    #[serde(rename_all = "camelCase")]
    SupervisorEngineOk {
        snapshot: serde_json::Value,
    },
    /// `{status, code?, error?}` of a `SupervisorChatToken`.
    SupervisorChatTokenOk {
        value: serde_json::Value,
    },
    /// Whether `SupervisorMoveHere` moved the supervisor here (false: it already ran here).
    SupervisorMoveHereOk {
        moved: bool,
    },
    /// The shared service's receipt for a `SupervisorRequestV1`.
    #[serde(rename = "supervisorRequestV1Ok", rename_all = "camelCase")]
    SupervisorRequestV1Ok {
        receipt: serde_json::Value,
    },
    /// Status and JSON body of the hub lifecycle handler.
    #[serde(rename_all = "camelCase")]
    LaneLifecycleOk {
        status: u16,
        value: serde_json::Value,
    },
    /// The view a `SupervisorReadV1` asked for.
    #[serde(rename = "supervisorReadV1Ok", rename_all = "camelCase")]
    SupervisorReadV1Ok {
        value: serde_json::Value,
    },
    /// The stored owner message and supervisor reply of a `SupervisorConverseV1`.
    #[serde(rename = "supervisorConverseV1Ok", rename_all = "camelCase")]
    SupervisorConverseV1Ok {
        value: serde_json::Value,
    },
    /// The answer of a `SupervisorChatV1` op.
    #[serde(rename = "supervisorChatOk", rename_all = "camelCase")]
    SupervisorChatOk {
        value: serde_json::Value,
    },
    /// The SetupStatus (status, run) or the adoption report (adoptAll).
    #[serde(rename_all = "camelCase")]
    SupervisorSetupOk {
        value: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    AttachOk {
        epoch: u64,
        session_id: String,
        start_sequence: Option<u64>,
        end_sequence: Option<u64>,
        gap: Option<ReplayGap>,
        #[serde(with = "base64_serde")]
        history: Bytes,
        #[serde(default)]
        pty_cols: Option<u16>,
        #[serde(default)]
        pty_rows: Option<u16>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        history_segments: Vec<HistorySegmentWire>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_generation: Option<u64>,
        /// The stream after this answer is binary frames instead of JSON lines. Set only for an
        /// attach that asked for it; omitted from the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        binary_output: bool,
        /// Who owns VT query replies for this attach. Omitted from the wire when `Client`.
        #[serde(default, skip_serializing_if = "VtQueryOwnership::is_default")]
        vt_query_ownership: VtQueryOwnership,
    },
    SaveSessionOk,
    #[serde(rename_all = "camelCase")]
    LoadSessionOk {
        session: Option<PersistedWorkspaceSession>,
    },
    ClearSessionOk,
    #[serde(rename_all = "camelCase")]
    RemoteStatusOk {
        status: DaemonRemoteStatus,
    },
    RemoteConfigureOk,
    #[serde(rename_all = "camelCase")]
    CapabilitiesOk {
        capabilities: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    RemotePairingCodeOk {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pairing_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_url: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RemoteListDevicesOk {
        devices: Vec<DeviceInfo>,
    },
    RemoteRevokeDeviceOk,
    #[serde(rename_all = "camelCase")]
    RemoteSetDevicePermissionOk {
        device: DeviceInfo,
    },
    RemoteSetActiveSelectionOk,
    RemoteSetWindowFocusedOk,
    SetSessionVisibilityOk,
    SessionMuteOk,
    #[serde(rename_all = "camelCase")]
    RemoteGetActiveSelectionOk {
        selection: Option<RemoteActiveDesktopSelection>,
    },
    SubscribeRemoteEventsOk,
    UpgradeScheduled,
    UpgradeNotNeeded,
    UpgradeDeferred,
    UpgradeUnsupported,
    #[serde(rename_all = "camelCase")]
    PrepareHandoverOk {
        legacy_socket_path: String,
        active_sessions: Vec<String>,
    },
    CommitHandoverOk,
    AbortHandoverOk,
    ReleaseRetainedSessionOk,
    #[serde(rename_all = "camelCase")]
    HandoverRejected {
        reason: String,
    },
    SubscribeDagOk,
    UnsubscribeDagOk,
    /// The JSON result of a `Mail` method.
    #[serde(rename_all = "camelCase")]
    MailOk {
        value: serde_json::Value,
    },
    SubscribeMailOk,
    SubscribeGridOk,
    #[serde(rename_all = "camelCase")]
    MailStatusOk {
        configured: bool,
        opened: bool,
    },
    /// Read-only broker readiness of this daemon generation.
    #[serde(rename_all = "camelCase")]
    VaultStatusV1Ok {
        status: crate::vault::VaultBrokerStatus,
    },
    /// Result of one presence-gated owner operation.
    #[serde(rename_all = "camelCase")]
    VaultOwnerV1Ok {
        result: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    RemoteDesktopHostState {
        state: RdHostState,
    },
    #[serde(rename_all = "camelCase")]
    RemoteDesktopLocalPairOk {
        pairing_id: String,
        key_b64: String,
        host_name: String,
        tcp_port: u16,
        udp_port: u16,
    },
    #[serde(rename_all = "camelCase")]
    AgentMemoryBlockOk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ReferenceChatIdentityOk {
        identity: DesktopReferenceChatIdentity,
    },
    #[serde(rename_all = "camelCase")]
    ReferenceChatOk {
        reply: DesktopReferenceChatReply,
    },
    /// `None` when the pane is not one this daemon forwards for: the GUI stages it locally.
    #[serde(rename_all = "camelCase")]
    ReferenceChatFileOk {
        #[serde(default)]
        reply: Option<DesktopChatFileReply>,
    },
    /// The owning host's answer to one forwarded Structured Chat op, or this daemon's refusal in
    /// the same `{ error: { code, message, details } }` shape. `host_id` is empty when no host
    /// was resolved.
    #[serde(rename_all = "camelCase")]
    StructuredChatForwardOk {
        host_id: String,
        status: u16,
        body: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    AgentGuardRulesOk {
        response: AgentGuardRulesResp,
    },
    #[serde(rename_all = "camelCase")]
    CommitOwnerResolveOk {
        response: CommitOwnerResolveResp,
    },
    #[serde(rename_all = "camelCase")]
    HistorySearchCrossProviderOk {
        response: HistorySearchCrossProviderResp,
    },
    #[serde(rename_all = "camelCase")]
    WorkloadWindowOk {
        response: WorkloadWindowResp,
    },
    /// Answers every `AccountProfiles*` request with the profiles and chains after it.
    #[serde(rename_all = "camelCase")]
    AccountProfilesOk {
        response: AccountProfilesListResp,
    },
    /// `snapshot` is absent when the host holds no stream under that key.
    #[serde(rename_all = "camelCase")]
    TerminalInputAckSnapshotOk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<TerminalInputAckSnapshotResp>,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
}

/// One desktop-directed remote event, streamed after `SubscribeRemoteEventsOk`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRemoteEvent {
    pub event: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DaemonStreamMessage<'a> {
    #[serde(rename_all = "camelCase")]
    Output {
        session_id: Cow<'a, str>,
        sequence: u64,
        #[serde(with = "base64_serde")]
        data: Bytes,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metrics_read_unix_micros: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Gap {
        session_id: Cow<'a, str>,
        requested_after_sequence: u64,
        available_from_sequence: u64,
    },
    #[serde(rename = "replayGap", rename_all = "camelCase")]
    Lagged {
        session_id: Cow<'a, str>,
        requested_after_sequence: u64,
        available_from_sequence: u64,
        start_sequence: Option<u64>,
        end_sequence: Option<u64>,
        #[serde(with = "base64_serde")]
        history: Bytes,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        segments: Vec<HistorySegmentWire>,
        /// Authoritative statement from the producer about whether this replay continues the
        /// subscriber's stream without loss. `available_from_sequence` cannot answer this: the
        /// server derives it from the snapshot start, which is indistinguishable from a sequence
        /// merely allocated by a resize ledger entry. `None` marks a legacy producer, where the
        /// only safe reading is a full rebuild.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_is_delta: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    AgentState {
        session_id: Cow<'a, str>,
        state: Cow<'a, str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Cow<'a, str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_session: Option<AgentProviderSession>,
        /// The question or blocker text behind a `blocked` state, when the producer knows it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Cow<'a, str>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_snapshot: bool,
        #[serde(
            default,
            skip_serializing_if = "AgentStateOrigin::is_wire_default",
            deserialize_with = "deserialize_lenient_origin"
        )]
        origin: AgentStateOrigin,
        /// Names a producer `origin` cannot carry without breaking older peers, whose origin enum
        /// has no fallback variant. A protocol report travels as the wire-default origin plus this
        /// marker; [`AgentStateOrigin::from_wire`] recombines them.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_lenient_option"
        )]
        state_source: Option<AgentStateWireSource>,
        /// How the turn behind an `idle` ended, when the producer said so.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_lenient_option"
        )]
        outcome: Option<AgentOutcome>,
        /// What a `blocked` session needs from the user, when the producer said so.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_lenient_option"
        )]
        kind: Option<AgentBlockedKind>,
        /// The newest action the agent reported for itself (`AgentStateReport::last_action`,
        /// already bounded), e.g. `Edited auth.rs`. Absent from older producers and omitted
        /// when unknown, so a frame without one stays byte-identical for older peers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_action: Option<Cow<'a, str>>,
    },
    /// What the daemon reads on this session's screen (its mirror): the agent the screen names and,
    /// on a reading the agent observer published, the activity the screen shows (`working`,
    /// `blocked`, `idle`). Without `state` it only refreshes the screen's agent, sent ahead of a
    /// report that names an engine (`omo`, `pi`) or nobody so the pane can name the real agent.
    /// The GUI runs no screen detection of its own. A client that predates this frame decodes it as
    /// unrecognized and skips it.
    #[serde(rename_all = "camelCase")]
    AgentScreen {
        session_id: Cow<'a, str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<Cow<'a, str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Cow<'a, str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_id: Option<Cow<'a, str>>,
    },
    #[serde(rename_all = "camelCase")]
    RemoteStatus {
        session_id: Cow<'a, str>,
        state: crate::terminal::remote::RemoteConnectionState,
        generation: u64,
        failure: Option<crate::terminal::remote::RemoteFailure>,
        replay_gap: Option<crate::terminal::remote::RemoteReplayGap>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        descriptor: Option<serde_json::Value>,
    },
    #[serde(rename_all = "camelCase")]
    Exit {
        session_id: Cow<'a, str>,
        exit_code: Option<i32>,
        /// Incarnation of the PTY whose stream ended. The frontend only accepts an exit for the
        /// incarnation it is bound to, so an exit without it cannot settle the pane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incarnation: Option<Cow<'a, str>>,
    },
    /// One mail backend event, on a `SubscribeMail` stream.
    Mail { event: ferryx_mail::host::MailEvent },
    #[serde(rename_all = "camelCase")]
    DagRunUpdated {
        workspace_id: Cow<'a, str>,
        project_path: Cow<'a, str>,
        snapshot: Box<crate::dag::journal::DagRunSnapshot>,
    },
    #[serde(rename_all = "camelCase")]
    DagInventory {
        workspace_id: Cow<'a, str>,
        project_path: Cow<'a, str>,
        runs: Vec<crate::dag::journal::DagRunSnapshot>,
    },
}

/// Who produced an agent-state frame.
///
/// The frame's `state` alone cannot answer "is this session still owned by an agent?": a running
/// agent reporting `idle` between turns and a daemon releasing a session whose agent process has
/// exited both look like `idle` on the wire. Consumers that choose between authoritative reports
/// and screen inference need that distinction, so it travels with the frame.
///
/// ROLLING-UPGRADE LIMITATION: this field is new, and the daemon that predates it emitted plain
/// `idle` frames for BOTH kinds of event — a self-report and a `release_foreground` /
/// `release_manual` release. A frame arriving without `origin` is therefore genuinely ambiguous,
/// not provably self-reported. It decodes to [`AgentStateOrigin::Agent`] because that is the
/// conservative choice for the consumer (it keeps extension ownership rather than handing a live
/// agent back to screen inference), NOT because the producer is known. While a predecessor daemon
/// still serves a session, its releases consequently do not re-arm screen inference on this side;
/// that session recovers when its next origin-carrying frame arrives.
///
/// WIRE RULE: older peers decode `origin` with no fallback variant, so an origin they do not know
/// fails the whole frame. [`AgentStateOrigin::Protocol`] therefore never serializes as itself
/// (`#[serde(skip)]`): it travels as the omitted wire default plus `stateSource: "protocol"`. An
/// unknown origin from a newer peer decodes to the default instead of failing the frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentStateOrigin {
    /// The agent reported its own state through the Ferryx extension. Authoritative.
    #[default]
    Agent,
    /// The daemon observed the agent process leave this PTY; the reported state is a release.
    ProcessReleased,
    /// The daemon observed an agent process running in this PTY again. Carries no new activity.
    ProcessObserved,
    /// The daemon read this pane's provider session id from the agent process itself (its open
    /// session file or resume argv) because the agent reports nothing of its own. It names the
    /// session only; the activity is still the screen's to infer, so it never suppresses inference.
    ProcessDiscovered,
    /// The user reset this session's activity by hand.
    ManualReset,
    /// The program in the pane reported its state through OSC 7501 (program status). It claims
    /// the activity like a self-report, but never replaces a live extension report.
    #[serde(skip)]
    Protocol,
}

/// Wire marker for producers that `origin` cannot name compatibly. See [`AgentStateOrigin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentStateWireSource {
    Protocol,
}

/// How a reported turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentOutcome {
    Done,
    Error,
}

/// What a blocked session needs from the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentBlockedKind {
    Permission,
    Question,
    Auth,
}

impl AgentStateOrigin {
    /// A frame from the agent itself is the wire default, so it is omitted when serializing and
    /// absence decodes back to it. See the type docs for why absence is ambiguous in practice.
    pub fn is_self_reported(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent)
    }

    /// Origins that serialize as the omitted `origin` field: the self-report, and a protocol
    /// report, which is marked by `stateSource` instead.
    pub fn is_wire_default(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent | AgentStateOrigin::Protocol)
    }

    /// The `stateSource` marker this origin travels with.
    pub fn wire_source(&self) -> Option<AgentStateWireSource> {
        match self {
            AgentStateOrigin::Protocol => Some(AgentStateWireSource::Protocol),
            _ => None,
        }
    }

    /// Recombines a decoded `origin` with its `stateSource` marker.
    pub fn from_wire(origin: AgentStateOrigin, source: Option<AgentStateWireSource>) -> Self {
        match (origin, source) {
            (AgentStateOrigin::Agent, Some(AgentStateWireSource::Protocol)) => {
                AgentStateOrigin::Protocol
            }
            (origin, _) => origin,
        }
    }

    /// Whether the state is the program's own report (extension or OSC 7501), which outranks the
    /// screen in `derive_status`.
    pub fn is_provider_report(&self) -> bool {
        matches!(self, AgentStateOrigin::Agent | AgentStateOrigin::Protocol)
    }

    /// Whether a frame of this origin claims the session's activity, which suppresses screen
    /// inference on the consumer: the agent's own report (for as long as it lives) and a process
    /// release (the exited agent's screen must not resurrect its activity), and a protocol report.
    /// A process sighting, a discovered provider session and a manual reset carry no activity of
    /// their own.
    pub fn claims_activity(&self) -> bool {
        match self {
            AgentStateOrigin::Agent
            | AgentStateOrigin::ProcessReleased
            | AgentStateOrigin::Protocol => true,
            AgentStateOrigin::ProcessObserved
            | AgentStateOrigin::ProcessDiscovered
            | AgentStateOrigin::ManualReset => false,
        }
    }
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

/// One line on the agent-state socket: an [`AgentStateReport`] plus the hook's guard decision.
///
/// `guardEvent` travels on the line rather than on the report because the report is also the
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
}

// Team-machine request/response payloads. They are frozen here as standalone structs; the
// `DaemonRequest` / `DaemonResponse` arms that carry them land together with their handlers.

/// What an agent guard rule does with a matching action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentGuardAction {
    Allow,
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
    /// The commit was written through a receipted git write of this session.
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

/// Serialize one daemon streaming message using the production newline-delimited JSON frame.
pub fn encode_daemon_stream_frame(message: &DaemonStreamMessage<'_>) -> serde_json::Result<String> {
    let mut frame = serde_json::to_string(message)?;
    frame.push('\n');
    Ok(frame)
}

/// Parse one daemon streaming message using the production newline-delimited JSON frame.
pub fn decode_daemon_stream_frame(frame: &str) -> serde_json::Result<DaemonStreamMessage<'static>> {
    serde_json::from_str(frame.trim())
}

/// Fixed header of a binary attach-stream frame, the same 20-byte shape as the GUI output channel
/// header (`ipc/terminal.rs`), all integers little-endian:
///
/// | offset | size | field |
/// |--------|------|-------|
/// | 0 | 1 | kind ([`BINARY_STREAM_KIND_OUTPUT`] or [`BINARY_STREAM_KIND_JSON`]) |
/// | 1 | 1 | flags (bit 0: an 8-byte read timestamp in micros follows the header) |
/// | 2 | 2 | reserved, zero |
/// | 4 | 8 | output sequence (zero for JSON) |
/// | 12 | 4 | payload length |
/// | 16 | 4 | reserved, zero |
///
/// An output payload is the raw terminal bytes; a JSON payload is one [`DaemonStreamMessage`]
/// object without the trailing newline. A reader skips a frame of unknown kind.
pub const BINARY_STREAM_HEADER_BYTES: usize = 20;
pub const BINARY_STREAM_KIND_OUTPUT: u8 = 1;
pub const BINARY_STREAM_KIND_JSON: u8 = 2;
const BINARY_STREAM_FLAG_READ_MICROS: u8 = 1 << 0;
/// Spare room the binary reader keeps for the next socket read. Frames are split off this shared
/// buffer without a copy, so one allocation serves every frame that fits in it, and a corrupt
/// length grows the buffer only as fast as bytes actually arrive.
const BINARY_STREAM_READ_CHUNK: usize = 64 * 1024;
const BINARY_STREAM_MIN_SPARE: usize = 4 * 1024;

fn push_binary_stream_header(buf: &mut Vec<u8>, kind: u8, flags: u8, sequence: u64, len: u32) {
    buf.push(kind);
    buf.push(flags);
    buf.extend_from_slice(&[0, 0]);
    buf.extend_from_slice(&sequence.to_le_bytes());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&[0, 0, 0, 0]);
}

fn frame_too_large() -> serde_json::Error {
    <serde_json::Error as serde::ser::Error>::custom("stream frame payload exceeds u32::MAX bytes")
}

/// Appends the header (and read timestamp) of a binary output frame carrying `data_len` bytes.
/// The caller writes the data itself, so the producer never copies a chunk into a frame buffer.
pub fn encode_binary_output_prefix(
    buf: &mut Vec<u8>,
    sequence: u64,
    metrics_read_unix_micros: Option<u64>,
    data_len: usize,
) -> serde_json::Result<()> {
    let len = u32::try_from(data_len).map_err(|_| frame_too_large())?;
    let flags = if metrics_read_unix_micros.is_some() {
        BINARY_STREAM_FLAG_READ_MICROS
    } else {
        0
    };
    push_binary_stream_header(buf, BINARY_STREAM_KIND_OUTPUT, flags, sequence, len);
    if let Some(micros) = metrics_read_unix_micros {
        buf.extend_from_slice(&micros.to_le_bytes());
    }
    Ok(())
}

/// Appends one stream message to `buf` in the framing the attach negotiated: a JSON line, or a
/// binary frame whose output payload is the raw bytes and whose control payload is the JSON object.
pub fn encode_daemon_stream_message(
    message: &DaemonStreamMessage<'_>,
    binary: bool,
    buf: &mut Vec<u8>,
) -> serde_json::Result<()> {
    if !binary {
        serde_json::to_writer(&mut *buf, message)?;
        buf.push(b'\n');
        return Ok(());
    }
    if let DaemonStreamMessage::Output {
        sequence,
        data,
        metrics_read_unix_micros,
        ..
    } = message
    {
        encode_binary_output_prefix(buf, *sequence, *metrics_read_unix_micros, data.len())?;
        buf.extend_from_slice(data);
        return Ok(());
    }
    let start = buf.len();
    push_binary_stream_header(buf, BINARY_STREAM_KIND_JSON, 0, 0, 0);
    serde_json::to_writer(&mut *buf, message)?;
    let len = u32::try_from(buf.len() - start - BINARY_STREAM_HEADER_BYTES)
        .map_err(|_| frame_too_large())?;
    buf[start + 12..start + 16].copy_from_slice(&len.to_le_bytes());
    Ok(())
}

/// One read from an attach stream.
#[derive(Debug)]
pub enum DaemonStreamRead {
    Message(DaemonStreamMessage<'static>),
    /// A complete frame this build does not understand; the stream continues after it.
    Unrecognized,
    /// The peer closed the stream (possibly mid-frame).
    End,
}

struct BinaryStreamHeader {
    kind: u8,
    has_read_micros: bool,
    sequence: u64,
    len: usize,
}

fn parse_binary_stream_header(header: &[u8; BINARY_STREAM_HEADER_BYTES]) -> BinaryStreamHeader {
    BinaryStreamHeader {
        kind: header[0],
        has_read_micros: header[1] & BINARY_STREAM_FLAG_READ_MICROS != 0,
        sequence: u64::from_le_bytes(header[4..12].try_into().expect("eight header bytes")),
        len: u32::from_le_bytes(header[12..16].try_into().expect("four header bytes")) as usize,
    }
}

fn binary_stream_message(
    header: &BinaryStreamHeader,
    read_micros: Option<u64>,
    payload: Bytes,
    session_id: &str,
) -> DaemonStreamRead {
    match header.kind {
        BINARY_STREAM_KIND_OUTPUT => DaemonStreamRead::Message(DaemonStreamMessage::Output {
            session_id: Cow::Owned(session_id.to_owned()),
            sequence: header.sequence,
            data: payload,
            metrics_read_unix_micros: read_micros,
        }),
        BINARY_STREAM_KIND_JSON => serde_json::from_slice(&payload)
            .map_or(DaemonStreamRead::Unrecognized, DaemonStreamRead::Message),
        _ => DaemonStreamRead::Unrecognized,
    }
}

/// Decodes the binary frame at the start of `frames` for the stream of `session_id` (an output
/// frame names no session: an attach stream carries exactly one) and removes it from `frames`.
/// The output payload is split off `frames` without a copy. Returns `None` while the frame is
/// incomplete, leaving `frames` untouched.
pub fn decode_binary_stream_frame(
    frames: &mut BytesMut,
    session_id: &str,
) -> Option<DaemonStreamRead> {
    let header: &[u8; BINARY_STREAM_HEADER_BYTES] =
        frames.get(..BINARY_STREAM_HEADER_BYTES)?.try_into().ok()?;
    let header = parse_binary_stream_header(header);
    let prefix = BINARY_STREAM_HEADER_BYTES + if header.has_read_micros { 8 } else { 0 };
    if frames.len() < prefix + header.len {
        return None;
    }
    let read_micros = header.has_read_micros.then(|| {
        u64::from_le_bytes(
            frames[BINARY_STREAM_HEADER_BYTES..prefix]
                .try_into()
                .expect("eight timestamp bytes"),
        )
    });
    bytes::Buf::advance(frames, prefix);
    let payload = frames.split_to(header.len).freeze();
    Some(binary_stream_message(
        &header,
        read_micros,
        payload,
        session_id,
    ))
}

/// Reads an attach stream in the framing its `AttachOk` negotiated. Binary frames are decoded out
/// of one shared read buffer, so an output payload reaches its consumer as a [`Bytes`] view of the
/// socket read with no per-frame allocation. Cancel-safe: a cancelled read loses nothing, the next
/// one resumes from the bytes already buffered.
pub struct DaemonStreamDecoder {
    binary: bool,
    session_id: String,
    line: String,
    frames: BytesMut,
}

impl DaemonStreamDecoder {
    pub fn new(binary: bool, session_id: impl Into<String>) -> Self {
        Self {
            binary,
            session_id: session_id.into(),
            line: String::new(),
            frames: BytesMut::new(),
        }
    }

    pub async fn read<R>(&mut self, reader: &mut R) -> std::io::Result<DaemonStreamRead>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        if !self.binary {
            self.line.clear();
            if self.line.capacity() > 128 * 1024 {
                self.line.shrink_to(64 * 1024);
            }
            if reader.read_line(&mut self.line).await? == 0 {
                return Ok(DaemonStreamRead::End);
            }
            return Ok(decode_daemon_stream_frame(self.line.as_str())
                .map_or(DaemonStreamRead::Unrecognized, DaemonStreamRead::Message));
        }
        loop {
            if let Some(read) = decode_binary_stream_frame(&mut self.frames, &self.session_id) {
                return Ok(read);
            }
            if self.frames.capacity() - self.frames.len() < BINARY_STREAM_MIN_SPARE {
                self.frames.reserve(BINARY_STREAM_READ_CHUNK);
            }
            if reader.read_buf(&mut self.frames).await? == 0 {
                return Ok(DaemonStreamRead::End);
            }
        }
    }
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
        remote_pid: Option<crate::ssh::bridge::RemotePid>,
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
    fn turn_sources_compat_still_decodes_old_requests_and_replies() {
        // The request an older GUI sends, with and without a session.
        for line in [
            r#"{"type":"turnSources","worktreePath":"/repo/wt","sessionId":"pty-1"}"#,
            r#"{"type":"turnSources","worktreePath":"/repo/wt"}"#,
        ] {
            let request: DaemonRequest = serde_json::from_str(line).unwrap();
            assert!(
                matches!(request, DaemonRequest::TurnSources { .. }),
                "{line}"
            );
        }
        // An older daemon's reply still carries recorded sources; it decodes without a schema.
        let reply: DaemonResponse = serde_json::from_str(
            r#"{"type":"turnSourcesOk","sources":[{"label":"Terminal","availability":{"state":"unavailable","reason":"NO_TURN_BOUNDARY_SIGNAL"}}]}"#,
        )
        .unwrap();
        assert!(
            matches!(reply, DaemonResponse::TurnSourcesOk { ref sources } if sources.len() == 1),
            "{reply:?}"
        );
        assert_eq!(
            serde_json::to_value(DaemonResponse::TurnSourcesOk {
                sources: Vec::new()
            })
            .unwrap(),
            serde_json::json!({ "type": "turnSourcesOk", "sources": [] })
        );
    }

    #[test]
    fn a_browser_request_round_trips_with_and_without_a_host() {
        // The wire form is what matters, and `DaemonRequest` carries no `PartialEq`: compare the
        // re-serialized value instead of deriving one across a hundred unrelated variants.
        let local = DaemonRequest::Browser {
            browser_id: "b1".into(),
            command: "navigate".into(),
            params: Some(serde_json::json!({ "url": "https://example.com" })),
            host_id: None,
            document_generation: None,
            browser_instance_id: None,
            desktop_epoch: None,
            lease_epoch: None,
            device_id: None,
            connection_id: None,
        };
        let line = serde_json::to_string(&local).unwrap();
        // A local command omits the host field entirely rather than sending null, so an older
        // daemon that does not know the field still parses this request.
        assert!(!line.contains("hostId"), "{line}");
        assert!(line.contains("\"browserId\":\"b1\""), "{line}");
        assert!(line.contains("\"command\":\"navigate\""), "{line}");
        let back: DaemonRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&local).unwrap()
        );

        // The same request naming a host keeps every other field and adds only the host.
        let remote = DaemonRequest::Browser {
            browser_id: "b1".into(),
            command: "navigate".into(),
            params: Some(serde_json::json!({ "url": "https://example.com" })),
            host_id: Some("air".into()),
            document_generation: None,
            browser_instance_id: None,
            desktop_epoch: None,
            lease_epoch: None,
            device_id: None,
            connection_id: None,
        };
        let line = serde_json::to_string(&remote).unwrap();
        assert!(line.contains("\"hostId\":\"air\""), "{line}");
        let back: DaemonRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&remote).unwrap()
        );
    }

    // Re-explore-4 G2: a discovered provider session names the conversation only. If it claimed
    // the activity, a kimi/copilot/gjc machine pane would lose screen inference the moment its id
    // was found, and those agents report no state of their own.
    #[test]
    fn a_process_discovered_frame_does_not_claim_the_activity() {
        assert!(!AgentStateOrigin::ProcessDiscovered.claims_activity());
        assert!(!AgentStateOrigin::ProcessDiscovered.is_self_reported());
        assert!(AgentStateOrigin::Agent.claims_activity());
        assert!(AgentStateOrigin::ProcessReleased.claims_activity());
        assert!(!AgentStateOrigin::ProcessObserved.claims_activity());
        assert!(!AgentStateOrigin::ManualReset.claims_activity());
        // It travels on the wire, unlike the self-reported default.
        let frame = DaemonStreamMessage::AgentState {
            session_id: "s".into(),
            state: "idle".into(),
            agent: Some("kimi".into()),
            provider_session: None,
            detail: None,
            is_snapshot: false,
            origin: AgentStateOrigin::ProcessDiscovered,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        };
        let line = serde_json::to_string(&frame).unwrap();
        assert!(line.contains("\"origin\":\"processDiscovered\""), "{line}");
        match serde_json::from_str::<DaemonStreamMessage>(&line).unwrap() {
            DaemonStreamMessage::AgentState { origin, .. } => {
                assert_eq!(origin, AgentStateOrigin::ProcessDiscovered)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn list_session_summaries_request_and_response_roundtrip() {
        let request = serde_json::to_string(&DaemonRequest::ListSessionSummaries).unwrap();
        assert_eq!(request, r#"{"type":"listSessionSummaries"}"#);
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&request).unwrap(),
            DaemonRequest::ListSessionSummaries
        ));
        let sessions = vec![
            SessionSummaryEntry {
                session_id: "local".into(),
                cwd: Some("/workspace".into()),
                running: true,
                daemon_epoch: Some("7".into()),
                incarnation: Some("inc-1".into()),
            },
            SessionSummaryEntry {
                session_id: "legacy".into(),
                cwd: None,
                running: false,
                daemon_epoch: None,
                incarnation: None,
            },
        ];
        let response = serde_json::to_string(&DaemonResponse::ListSessionSummariesOk {
            epoch: 9,
            sessions: sessions.clone(),
        })
        .unwrap();
        assert!(response.contains("\"daemonEpoch\":\"7\""));
        assert!(response.contains("\"sessionId\":\"local\""));
        match serde_json::from_str::<DaemonResponse>(&response).unwrap() {
            DaemonResponse::ListSessionSummariesOk {
                epoch,
                sessions: decoded,
            } => {
                assert_eq!(epoch, 9);
                assert_eq!(decoded, sessions);
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn daemon_roundtrips_direct_path_status() {
        use crate::paired_host::direct_metrics::{
            DirectPathStatusResponse, DirectPeerStatus, DirectSide,
        };
        use crate::paired_host::route_view::HostRouteState;
        let request = serde_json::to_string(&DaemonRequest::DirectPathStatus).unwrap();
        assert_eq!(request, r#"{"type":"directPathStatus"}"#);
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&request).unwrap(),
            DaemonRequest::DirectPathStatus
        ));

        let status = DirectPathStatusResponse {
            peers: vec![DirectPeerStatus {
                peer_id: "https://relay.example/host/m-1".into(),
                side: DirectSide::Client,
                attempts: 3,
                successes: 1,
                failures: [("transport".to_owned(), 2)].into_iter().collect(),
                skips: Default::default(),
                route: Some(HostRouteState::Direct),
                last_change_unix_ms: Some(1_700_000_000_000),
                rtt_samples: 1,
                rtt_p50_ms: Some(12.5),
                rtt_p95_ms: Some(12.5),
            }],
        };
        let response = serde_json::to_value(DaemonResponse::DirectPathStatusOk {
            status: status.clone(),
        })
        .unwrap();
        assert_eq!(response["type"], "directPathStatusOk");
        assert_eq!(response["peers"][0]["route"], "direct");
        match serde_json::from_value::<DaemonResponse>(response).unwrap() {
            DaemonResponse::DirectPathStatusOk { status: decoded } => assert_eq!(decoded, status),
            other => panic!("unexpected response: {other:?}"),
        }
        // A daemon with nothing to report still answers a decodable, empty list.
        let empty: DaemonResponse =
            serde_json::from_str(r#"{"type":"directPathStatusOk"}"#).unwrap();
        assert!(
            matches!(empty, DaemonResponse::DirectPathStatusOk { status } if status.peers.is_empty())
        );
    }

    #[test]
    fn describe_live_sessions_request_is_additive_and_roundtrips() {
        let json = serde_json::to_string(&DaemonRequest::DescribeLiveSessions).unwrap();
        assert_eq!(json, r#"{"type":"describeLiveSessions"}"#);
        let back: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, DaemonRequest::DescribeLiveSessions));
        assert_eq!(
            serde_json::to_string(&DaemonRequest::ListSessions).unwrap(),
            r#"{"type":"listSessions"}"#
        );
    }

    #[test]
    fn describe_live_sessions_response_roundtrips_camel_case() {
        let resp = DaemonResponse::DescribeLiveSessionsOk {
            epoch: 7,
            sessions: vec![
                LiveSessionInfo::local("local-1".into(), Some(4242), Some(1_700_000_000_000), true),
                LiveSessionInfo::remote(
                    LiveSessionKind::Ssh,
                    "ssh-1".into(),
                    Some(crate::ssh::bridge::RemotePid(99)),
                    true,
                    false,
                ),
            ],
        };
        let value = serde_json::to_value(&resp).unwrap();
        assert_eq!(value["type"], "describeLiveSessionsOk");
        assert_eq!(value["sessions"][0]["kind"], "local");
        assert_eq!(value["sessions"][0]["localChildPid"], 4242);
        assert_eq!(
            value["sessions"][0]["localChildStartTime"],
            1_700_000_000_000u64
        );
        assert!(value["sessions"][0]["remotePid"].is_null());
        assert_eq!(value["sessions"][1]["kind"], "ssh");
        assert_eq!(value["sessions"][1]["remotePid"], 99);
        assert_eq!(value["sessions"][1]["connected"], false);
        let back: DaemonResponse = serde_json::from_value(value).unwrap();
        match back {
            DaemonResponse::DescribeLiveSessionsOk { epoch, sessions } => {
                assert_eq!(epoch, 7);
                assert_eq!(sessions.len(), 2);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn remote_pid_is_never_placed_in_local_child_pid() {
        for kind in [
            LiveSessionKind::Ssh,
            LiveSessionKind::Paired,
            LiveSessionKind::Local,
        ] {
            let info = LiveSessionInfo::remote(
                kind,
                "r".into(),
                Some(crate::ssh::bridge::RemotePid(1234)),
                true,
                true,
            );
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
    fn spawn_session_id_roundtrips_and_defaults_to_none() {
        let id = "0b8f5a3e-3c1d-4f6a-9b2e-7d4c1a2b3c4d";
        let with_id = DaemonRequest::Spawn {
            client_request_id: "req-sid".into(),
            workspace_id: "ws".into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            startup: None,
            local_split: None,
            session_id: Some(id.into()),
        };
        let encoded = serde_json::to_value(&with_id).expect("encode spawn with sessionId");
        assert_eq!(encoded["sessionId"], id);
        let decoded: DaemonRequest =
            serde_json::from_value(encoded).expect("decode spawn with sessionId");
        assert!(
            matches!(decoded, DaemonRequest::Spawn { session_id: Some(ref got), .. } if got == id)
        );

        let without_id = DaemonRequest::Spawn {
            client_request_id: "req-sid".into(),
            workspace_id: "ws".into(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            startup: None,
            local_split: None,
            session_id: None,
        };
        let encoded = serde_json::to_value(&without_id).expect("encode spawn without sessionId");
        assert!(
            encoded.get("sessionId").is_none(),
            "absent id must not be serialized"
        );
        let decoded: DaemonRequest =
            serde_json::from_value(encoded).expect("decode spawn without sessionId");
        assert!(matches!(
            decoded,
            DaemonRequest::Spawn {
                session_id: None,
                ..
            }
        ));
        // The version this file's DTOs belong to, stated so a bump cannot land here unnoticed.
        // Gated on the QA feature for the same reason as `capability_constant_and_protocol_version_pinned`:
        // `--all-features` raises the constant to the QA value and a bare 6 would fail there.
        #[cfg(not(feature = "qa-protocol-bump"))]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 6);
        #[cfg(feature = "qa-protocol-bump")]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 7);
    }

    #[test]
    fn agent_screen_frame_round_trips_and_omits_absent_fields() {
        let reading = DaemonStreamMessage::AgentScreen {
            session_id: "s".into(),
            state: Some("blocked".into()),
            agent: Some("claude".into()),
            rule_id: Some("claude-approval".into()),
        };
        let wire = serde_json::to_value(&reading).expect("encode reading");
        assert_eq!(
            wire,
            serde_json::json!({"type":"agentScreen","sessionId":"s","state":"blocked",
                "agent":"claude","ruleId":"claude-approval"})
        );
        assert_eq!(
            decode_daemon_stream_frame(&wire.to_string()).expect("decode reading"),
            reading
        );
        let identity = DaemonStreamMessage::AgentScreen {
            session_id: "s".into(),
            state: None,
            agent: None,
            rule_id: None,
        };
        let wire = serde_json::to_string(&identity).expect("encode identity");
        assert_eq!(wire, r#"{"type":"agentScreen","sessionId":"s"}"#);
        assert_eq!(
            decode_daemon_stream_frame(&wire).expect("decode identity"),
            identity
        );
    }

    #[test]
    fn local_split_reliability_dto_legacy_defaults() {
        let legacy = serde_json::json!({"type":"spawn", "clientRequestId":"legacy-not-a-uuid",
            "workspaceId":"ws", "worktree":null, "cwd":null, "cols":80, "rows":24});
        let decoded: DaemonRequest = serde_json::from_value(legacy.clone()).expect("legacy spawn");
        assert!(matches!(
            &decoded,
            DaemonRequest::Spawn {
                local_split: None,
                ..
            }
        ));
        assert_eq!(
            serde_json::to_value(decoded).expect("encode legacy spawn"),
            legacy
        );
        let handshake = serde_json::json!({"type":"handshakeOk", "version":5, "pid":1, "epoch":42});
        let decoded: DaemonResponse =
            serde_json::from_value(handshake.clone()).expect("legacy handshake");
        assert!(matches!(&decoded, DaemonResponse::HandshakeOk {
            capabilities, admission_time_unix_ms: None, .. } if capabilities.is_empty()));
        assert_eq!(
            serde_json::to_value(decoded).expect("encode legacy handshake"),
            handshake
        );
        #[cfg(not(feature = "qa-protocol-bump"))]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 6);
        #[cfg(feature = "qa-protocol-bump")]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 7);
    }

    #[test]
    fn local_split_reliability_dto_handshake_capability_and_time() {
        let wire = serde_json::json!({"type":"handshakeOk", "version":5, "pid":1,
            "epoch":u64::MAX, "capabilities":[LOCAL_SPLIT_LIFECYCLE_CAPABILITY],
            "admissionTimeUnixMs":1700000000000_u64});
        let decoded: DaemonResponse = serde_json::from_value(wire.clone()).expect("handshake");
        assert_eq!(
            serde_json::to_value(decoded).expect("handshake encode"),
            wire
        );
    }

    #[test]
    fn local_split_reliability_dto_operation_requests_roundtrip() {
        for kind in ["spawnOperationStatus", "cancelSpawnOperation"] {
            let wire = serde_json::json!({"type":kind,
                "clientRequestId":"550e8400-e29b-41d4-a716-446655440000",
                "originEpoch":u64::MAX, "expiresAtUnixMs":600001});
            let request: DaemonRequest =
                serde_json::from_value(wire.clone()).expect("operation request");
            assert_eq!(
                serde_json::to_value(request).expect("encode operation"),
                wire
            );
        }
    }

    #[test]
    fn local_split_reliability_dto_attempt_budget_is_not_prepared_identity() {
        let prepared: PreparedLocalSplit = serde_json::from_value(serde_json::json!({
            "identity":{"requestId":"550e8400-e29b-41d4-a716-446655440000",
                "originEpoch":"18446744073709551615", "expiresAtUnixMs":600001},
            "workspaceId":"ws", "worktree":null, "cwd":"/repo", "shell":null,
            "cols":80, "rows":24}))
        .expect("prepared inputs");
        let first = SplitOperationRequest::Status {
            identity: prepared.identity.clone(),
            remaining_ms: 9000,
        };
        let retry = SplitOperationRequest::Status {
            identity: prepared.identity.clone(),
            remaining_ms: 2000,
        };
        let first = serde_json::to_value(first).expect("first budget");
        let retry = serde_json::to_value(retry).expect("retry budget");
        assert_eq!(first["identity"], retry["identity"]);
        assert_ne!(first["remainingMs"], retry["remainingMs"]);
        let frozen = serde_json::to_value(&prepared).expect("frozen preparation");
        assert!(frozen.get("remainingMs").is_none());
        assert!(frozen["identity"].get("remainingMs").is_none());
        assert_eq!(
            serde_json::from_value::<PreparedLocalSplit>(frozen).expect("decode frozen"),
            prepared
        );
    }

    #[test]
    fn local_split_reliability_dto_reliable_spawn_roundtrip() {
        let wire = serde_json::json!({"type":"spawn", "clientRequestId":"550e8400-e29b-41d4-a716-446655440000",
            "workspaceId":"ws", "worktree":null, "cwd":"/repo", "cols":80, "rows":24,
            "localSplit":{"originEpoch":42, "expiresAtUnixMs":600001, "remainingMs":9000}});
        let decoded: DaemonRequest = serde_json::from_value(wire.clone()).expect("reliable spawn");
        assert_eq!(
            serde_json::to_value(decoded).expect("encode reliable spawn"),
            wire
        );
    }

    #[test]
    fn local_split_reliability_dto_all_operation_states_roundtrip() {
        let session = serde_json::json!({"sessionId":"pty", "workspaceId":"ws", "worktree":null,
            "cwd":"/repo", "cols":80, "rows":24, "running":true,
            "startSequence":1, "endSequence":2, "lastOutputAgeMs":3, "suspended":false});
        for operation in [
            serde_json::json!({"state":"absent", "canCreate":false}),
            serde_json::json!({"state":"pending", "cancelRequested":true}),
            serde_json::json!({"state":"created", "sessionId":"pty", "daemonEpoch":u64::MAX,
                "session":session, "ownership":"created"}),
            serde_json::json!({"state":"cancelled"}),
            serde_json::json!({"state":"exited"}),
            serde_json::json!({"state":"failed", "error":{"code":SPAWN_REQUEST_EXPIRED,
                "message":"expired"}, "noChild":true}),
            serde_json::json!({"state":"unknown", "reason":"epochChanged"}),
            serde_json::json!({"state":"unknown", "reason":"publicationUncertain"}),
        ] {
            let wire = serde_json::json!({"type":"spawnOperationOk", "operation":operation});
            let decoded: DaemonResponse =
                serde_json::from_value(wire.clone()).expect("operation result");
            assert_eq!(serde_json::to_value(decoded).expect("encode result"), wire);
        }
    }

    #[test]
    fn local_split_reliability_dto_failed_requires_no_child_true() {
        for no_child in [serde_json::Value::Bool(false), serde_json::Value::Null] {
            let wire = serde_json::json!({"state":"failed", "error":{"code":SPAWN_CANCELLED,
                "message":"cancelled"}, "noChild":no_child});
            assert!(serde_json::from_value::<SplitOperationResult>(wire).is_err());
        }
        assert!(
            serde_json::from_value::<SplitOperationResult>(serde_json::json!({
            "state":"failed", "error":{"code":SPAWN_CANCELLED,"message":"cancelled"}}))
            .is_err()
        );
    }

    #[test]
    fn local_split_reliability_dto_tauri_epoch_and_prepare_roundtrip() {
        let identity = serde_json::json!({"requestId":"550e8400-e29b-41d4-a716-446655440000",
            "originEpoch":"18446744073709551615", "expiresAtUnixMs":600001});
        for action in ["status", "cancel"] {
            let wire =
                serde_json::json!({"action":action, "identity":identity, "remainingMs":3000});
            let decoded: SplitOperationRequest =
                serde_json::from_value(wire.clone()).expect("Tauri request");
            assert_eq!(serde_json::to_value(decoded).expect("encode request"), wire);
            let wire = serde_json::json!({"action":action, "operation":{"state":"created",
                "sessionId":"pty", "daemonEpoch":"18446744073709551615", "ownership":"created",
                "session":{"sessionId":"pty","workspaceId":null,"worktree":null,"cwd":null,
                    "cols":80,"rows":24,"running":true,"startSequence":null,"endSequence":null,"lastOutputAgeMs":null,"suspended":false}}});
            let decoded: SplitOperationResponse =
                serde_json::from_value(wire.clone()).expect("Tauri response");
            assert_eq!(
                serde_json::to_value(decoded).expect("encode response"),
                wire
            );
        }
        let wire = serde_json::json!({"action":"prepare", "prepared":{"identity":identity,
            "workspaceId":"ws","worktree":null,"cwd":"/repo","shell":null,"cols":80,"rows":24}});
        let decoded: SplitOperationResponse =
            serde_json::from_value(wire.clone()).expect("prepared response");
        assert_eq!(
            serde_json::to_value(decoded).expect("encode prepared"),
            wire
        );
        let request: SplitOperationRequest = serde_json::from_value(serde_json::json!({
            "action":"prepare", "requestId":"550e8400-e29b-41d4-a716-446655440000",
            "request":{"workspaceId":"ws","worktree":null}, "remainingMs":9000}))
        .expect("prepare request");
        assert!(matches!(
            request,
            SplitOperationRequest::Prepare {
                remaining_ms: 9000,
                ..
            }
        ));
    }

    #[test]
    fn local_split_reliability_dto_error_codes_and_delivery_roundtrip() {
        for code in [
            SPAWN_REQUEST_CONFLICT,
            SPAWN_REQUEST_EXPIRED,
            SPAWN_EPOCH_CHANGED,
            SPAWN_ATTEMPT_TIMEOUT,
            SPAWN_CANCELLED,
            "UNSUPPORTED_CAPABILITY",
        ] {
            let wire = serde_json::json!({"code":code, "message":"failure", "details":{
                "requestId":"550e8400-e29b-41d4-a716-446655440000", "originEpoch":"42",
                "stage":"handshake", "delivery":"notSent", "operationState":"absent"}});
            let error: crate::ipc::IpcError =
                serde_json::from_value(wire.clone()).expect("structured error");
            assert_eq!(serde_json::to_value(error).expect("encode error"), wire);
            let details: SplitErrorDetails =
                serde_json::from_value(wire["details"].clone()).expect("typed details");
            assert_eq!(
                serde_json::to_value(details).expect("encode details"),
                wire["details"]
            );
        }
    }

    #[test]
    fn local_split_reliability_dto_qa_feature_is_nondefault() {
        let manifest: toml::Value =
            toml::from_str(include_str!("../../Cargo.toml")).expect("manifest");
        let features = manifest["features"].as_table().expect("features");
        assert_eq!(
            features["local-split-qa"]
                .as_array()
                .expect("QA feature")
                .len(),
            0
        );
        assert!(!features["default"]
            .as_array()
            .expect("defaults")
            .iter()
            .any(|value| value.as_str() == Some("local-split-qa")));
        assert!(manifest["dev-dependencies"]["tokio"]["features"]
            .as_array()
            .expect("test features")
            .iter()
            .any(|value| value.as_str() == Some("test-util")));
    }

    #[test]
    fn every_supervisor_goal_action_round_trips_on_the_daemon_wire() {
        use ferryx_hub::goals::contract::RequirementSpec;
        use ferryx_hub::goals::GoalMode;
        let requirement = RequirementSpec {
            id: "r1".into(),
            text: "tests pass".into(),
            verifier: "cargo test".into(),
        };
        let cases = vec![
            (
                SupervisorGoalAction::Set {
                    lane_key: "ledger".into(),
                    requirements: vec![requirement.clone()],
                    mode: Some(GoalMode::Full),
                    turn_limit: Some(7),
                },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"set","laneKey":"ledger",
                    "requirements":[{"id":"r1","text":"tests pass","verifier":"cargo test"}],"mode":"full","turnLimit":7}}),
            ),
            (
                SupervisorGoalAction::Set {
                    lane_key: "ledger".into(),
                    requirements: vec![requirement],
                    mode: None,
                    turn_limit: None,
                },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"set","laneKey":"ledger",
                    "requirements":[{"id":"r1","text":"tests pass","verifier":"cargo test"}]}}),
            ),
            (
                SupervisorGoalAction::Show {
                    lane_key: "ledger".into(),
                },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"show","laneKey":"ledger"}}),
            ),
            (
                SupervisorGoalAction::Mode {
                    lane_key: "ledger".into(),
                    mode: GoalMode::Supervised,
                },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"mode","laneKey":"ledger","mode":"supervised"}}),
            ),
            (
                SupervisorGoalAction::Approve {
                    lane_key: "ledger".into(),
                },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"approve","laneKey":"ledger"}}),
            ),
            (
                SupervisorGoalAction::Discard {
                    lane_key: "ledger".into(),
                },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"discard","laneKey":"ledger"}}),
            ),
            (
                SupervisorGoalAction::AcceptRevision { id: 3 },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"acceptRevision","id":3}}),
            ),
            (
                SupervisorGoalAction::RejectRevision { id: 4 },
                serde_json::json!({"type":"supervisorGoal","request":{"action":"rejectRevision","id":4}}),
            ),
        ];
        for (action, wire) in cases {
            let request = DaemonRequest::SupervisorGoal {
                request: action.clone(),
                supervisor_id: None,
            };
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            match serde_json::from_value::<DaemonRequest>(wire).unwrap() {
                DaemonRequest::SupervisorGoal { request, .. } => assert_eq!(request, action),
                other => panic!("decoded as {other:?}"),
            }
        }
        let refused = serde_json::from_value::<DaemonRequest>(serde_json::json!(
            {"type":"supervisorGoal","request":{"action":"mode","laneKey":"ledger","mode":"turbo"}}
        ));
        assert!(refused.is_err(), "an unknown mode is refused on the wire");
        let ok = DaemonResponse::SupervisorGoalOk {
            snapshot: serde_json::json!({"lanes": []}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains(r#""type":"supervisorGoalOk""#), "{text}");
        assert!(matches!(
            serde_json::from_str::<DaemonResponse>(&text).unwrap(),
            DaemonResponse::SupervisorGoalOk { .. }
        ));
    }

    #[test]
    fn direct_supervisor_controls_round_trip_and_only_changes_are_owner_gated() {
        let pause = serde_json::json!({"type":"supervisorGlobalPause","paused":true});
        let request: DaemonRequest = serde_json::from_value(pause.clone()).unwrap();
        assert!(matches!(
            request,
            DaemonRequest::SupervisorGlobalPause { paused: true, .. }
        ));
        assert_eq!(serde_json::to_value(&request).unwrap(), pause);
        assert!(request.is_owner_supervisor_control());

        let undo: DaemonRequest =
            serde_json::from_value(serde_json::json!({"type":"supervisorActionUndo","id":7}))
                .unwrap();
        assert!(matches!(
            undo,
            DaemonRequest::SupervisorActionUndo { id: 7, .. }
        ));
        assert!(undo.is_owner_supervisor_control());

        let enable: DaemonRequest =
            serde_json::from_value(serde_json::json!({"type":"agentControlEnableOwner"})).unwrap();
        assert!(enable.is_owner_supervisor_control());

        let read: DaemonRequest =
            serde_json::from_value(serde_json::json!({"type":"supervisorSettings"})).unwrap();
        assert!(matches!(
            read,
            DaemonRequest::SupervisorSettings { enabled: None, .. }
        ));
        assert!(
            !read.is_owner_supervisor_control(),
            "reading the settings changes nothing"
        );
        let turn_on: DaemonRequest =
            serde_json::from_value(serde_json::json!({"type":"supervisorSettings","enabled":true}))
                .unwrap();
        assert!(
            turn_on.is_owner_supervisor_control(),
            "turning it on is an owner decision"
        );
        assert_eq!(
            serde_json::to_value(&read).unwrap(),
            serde_json::json!({"type":"supervisorSettings"}),
            "an absent switch is omitted on the wire"
        );
        assert!(!DaemonRequest::SupervisorSnapshot {
            supervisor_id: None
        }
        .is_owner_supervisor_control());

        let start: DaemonRequest =
            serde_json::from_value(serde_json::json!({"type":"supervisorHubStart"})).unwrap();
        assert!(matches!(start, DaemonRequest::SupervisorHubStart { .. }));
        assert_eq!(
            serde_json::to_value(&start).unwrap(),
            serde_json::json!({"type":"supervisorHubStart"})
        );
        assert!(
            start.is_owner_supervisor_control(),
            "starting the hub undoes the owner's Stop"
        );

        let ok = DaemonResponse::SupervisorControlOk {
            result: serde_json::json!({"paused": true}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains(r#""type":"supervisorControlOk""#), "{text}");
    }

    #[test]
    fn supervisor_dispatch_actions_round_trip_on_the_daemon_wire() {
        let status = DaemonRequest::SupervisorDispatch {
            request: SupervisorDispatchAction::Status {
                goal_id: "g-1".into(),
            },
            supervisor_id: None,
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({"type":"supervisorDispatch","request":{"action":"status","goalId":"g-1"}})
        );
        let wire = serde_json::json!({"type":"supervisorDispatch","request":{
            "action":"submit","messageId":"m-1","body":"Create result.txt","hostId":"paired-1","sessionId":"pane-1",
            "work":{"title":"t","instruction":"i","requirements":[{"id":"r1","text":"x","verifier":"v"}]}
        }});
        match serde_json::from_value::<DaemonRequest>(wire.clone()).unwrap() {
            DaemonRequest::SupervisorDispatch { request, .. } => {
                assert!(request.mutates());
                assert!(
                    matches!(&request, SupervisorDispatchAction::Submit { session_id: Some(session), host_id: Some(host), .. }
                    if session == "pane-1" && host == "paired-1")
                );
                let back = DaemonRequest::SupervisorDispatch {
                    request,
                    supervisor_id: None,
                };
                assert_eq!(
                    serde_json::to_value(&back).unwrap()["request"]["sessionId"],
                    "pane-1"
                );
            }
            other => panic!("decoded as {other:?}"),
        }
        assert!(!SupervisorDispatchAction::Status {
            goal_id: "g".into()
        }
        .mutates());
        // The pane is the owner's choice on the request, never a field of the model's work.
        let smuggled = serde_json::json!({"type":"supervisorDispatch","request":{
            "action":"submit","messageId":"m-1","body":"b",
            "work":{"title":"t","instruction":"i","requirements":[],"sessionId":"pane-1"}
        }});
        assert!(serde_json::from_value::<DaemonRequest>(smuggled).is_err());
        let ok = DaemonResponse::SupervisorDispatchOk {
            result: serde_json::json!({"goal": null}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains(r#""type":"supervisorDispatchOk""#), "{text}");
        assert!(matches!(
            serde_json::from_str::<DaemonResponse>(&text).unwrap(),
            DaemonResponse::SupervisorDispatchOk { .. }
        ));
    }

    #[test]
    fn every_supervisor_engine_action_round_trips_on_the_daemon_wire() {
        let cases = vec![
            (
                SupervisorEngineAction::Status,
                serde_json::json!({"type":"supervisorEngine","request":{"action":"status"}}),
            ),
            (
                SupervisorEngineAction::Assess {
                    prompt: "grade this".into(),
                },
                serde_json::json!({"type":"supervisorEngine","request":{"action":"assess","prompt":"grade this"}}),
            ),
            (
                SupervisorEngineAction::AssessGoal {
                    goal_id: "g-1".into(),
                },
                serde_json::json!({"type":"supervisorEngine","request":{"action":"assessGoal","goalId":"g-1"}}),
            ),
        ];
        for (action, wire) in cases {
            let request = DaemonRequest::SupervisorEngine {
                request: action.clone(),
                supervisor_id: None,
            };
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            match serde_json::from_value::<DaemonRequest>(wire).unwrap() {
                DaemonRequest::SupervisorEngine { request, .. } => assert_eq!(request, action),
                other => panic!("decoded as {other:?}"),
            }
        }
        let refused = serde_json::from_value::<DaemonRequest>(serde_json::json!(
            {"type":"supervisorEngine","request":{"action":"assess"}}
        ));
        assert!(
            refused.is_err(),
            "an assessment without a prompt is refused on the wire"
        );
        let ok = DaemonResponse::SupervisorEngineOk {
            snapshot: serde_json::json!({"engine": {"state": "ready"}}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains(r#""type":"supervisorEngineOk""#), "{text}");
        assert!(matches!(
            serde_json::from_str::<DaemonResponse>(&text).unwrap(),
            DaemonResponse::SupervisorEngineOk { .. }
        ));
    }

    #[test]
    fn the_supervisor_request_envelope_round_trips_on_the_daemon_wire() {
        let envelope = serde_json::json!({"requestId": "r1", "goalId": "g1", "expectedRevision": 3,
            "action": "pause", "payload": {"reason": "lunch"}});
        let request = DaemonRequest::SupervisorRequestV1 {
            envelope: envelope.clone(),
            cli: true,
            mcp: false,
            supervisor_id: None,
        };
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "supervisorRequestV1", "envelope": envelope, "cli": true})
        );
        match serde_json::from_value::<DaemonRequest>(wire).unwrap() {
            DaemonRequest::SupervisorRequestV1 {
                envelope: decoded,
                cli,
                mcp,
                ..
            } => {
                assert_eq!(decoded, envelope);
                assert!(cli);
                assert!(!mcp);
            }
            other => panic!("decoded as {other:?}"),
        }
        // An MCP-forwarded request carries `mcp: true`; it round-trips.
        let forwarded = DaemonRequest::SupervisorRequestV1 {
            envelope: envelope.clone(),
            cli: true,
            mcp: true,
            supervisor_id: None,
        };
        let wire = serde_json::to_value(&forwarded).unwrap();
        assert_eq!(wire["mcp"], true);
        assert!(matches!(
            serde_json::from_value::<DaemonRequest>(wire).unwrap(),
            DaemonRequest::SupervisorRequestV1 {
                cli: true,
                mcp: true,
                ..
            }
        ));
        // `cli` defaults to the desktop.
        let desktop: DaemonRequest = serde_json::from_value(serde_json::json!(
            {"type": "supervisorRequestV1", "envelope": {"requestId": "r", "action": "message", "payload": {"text": "hi"}}}
        ))
        .unwrap();
        assert!(matches!(
            desktop,
            DaemonRequest::SupervisorRequestV1 { cli: false, .. }
        ));
        let ok = DaemonResponse::SupervisorRequestV1Ok {
            receipt: serde_json::json!({"goalId": "g1", "revision": 4}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains(r#""type":"supervisorRequestV1Ok""#), "{text}");
        assert!(matches!(
            serde_json::from_str::<DaemonResponse>(&text).unwrap(),
            DaemonResponse::SupervisorRequestV1Ok { receipt } if receipt["revision"] == 4
        ));
    }

    #[test]
    fn mail_requests_and_events_round_trip_on_the_daemon_wire() {
        let call = DaemonRequest::Mail {
            method: "ListEmails".into(),
            args: serde_json::json!(["a", "f", 50, 0]),
        };
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "mail", "method": "ListEmails", "args": ["a", "f", 50, 0]})
        );
        assert!(matches!(
            serde_json::from_value::<DaemonRequest>(wire).unwrap(),
            DaemonRequest::Mail { .. }
        ));
        assert_eq!(
            serde_json::to_value(DaemonRequest::SubscribeMail).unwrap(),
            serde_json::json!({"type": "subscribeMail"})
        );
        let ok = DaemonResponse::MailOk {
            value: serde_json::json!([]),
        };
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            serde_json::json!({"type": "mailOk", "value": []})
        );
        let frame = DaemonStreamMessage::Mail {
            event: ferryx_mail::host::MailEvent::AccountsChanged {
                account_id: "a".into(),
            },
        };
        let text = serde_json::to_string(&frame).unwrap();
        assert_eq!(
            text,
            r#"{"type":"mail","event":{"kind":"accountsChanged","accountId":"a"}}"#
        );
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage<'static>>(&text).unwrap(),
            frame
        );
    }

    /// Contract C1: the scheduler, sync and dead-lettered mutation events ride the same
    /// `mail` stream frame. A client whose `MailEvent` predates a kind fails to parse only
    /// that frame, and `DaemonClient::subscribe_mail` skips frames it cannot parse, so an
    /// older GUI keeps receiving the kinds it knows.
    #[test]
    fn newer_mail_event_kinds_ride_the_mail_frame_and_unknown_kinds_are_skippable() {
        let frame = DaemonStreamMessage::Mail {
            event: ferryx_mail::host::MailEvent::Scheduler {
                event: "sendLaterSent".into(),
                item_id: "s1".into(),
                account_id: Some("a".into()),
                email_id: None,
                error: None,
            },
        };
        let text = serde_json::to_string(&frame).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"type": "mail", "event": {
                "kind": "scheduler", "event": "sendLaterSent", "itemId": "s1",
                "accountId": "a", "emailId": null, "error": null,
            }})
        );
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage<'static>>(&text).unwrap(),
            frame
        );
        let sync = DaemonStreamMessage::Mail {
            event: ferryx_mail::host::MailEvent::Sync {
                account_id: "a".into(),
                state: "started".into(),
                error: None,
            },
        };
        let text = serde_json::to_string(&sync).unwrap();
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage<'static>>(&text).unwrap(),
            sync
        );
        let failed = DaemonStreamMessage::Mail {
            event: ferryx_mail::host::MailEvent::MutationFailed {
                account_id: "a".into(),
                email_ids: vec!["e1".into()],
                op: "move".into(),
                error: "gone".into(),
            },
        };
        let text = serde_json::to_string(&failed).unwrap();
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage<'static>>(&text).unwrap(),
            failed
        );

        // A kind this build does not know is an error for that one frame, never a panic.
        let future = r#"{"type":"mail","event":{"kind":"somethingNewer","accountId":"a"}}"#;
        assert!(serde_json::from_str::<DaemonStreamMessage<'static>>(future).is_err());
    }

    #[test]
    fn the_supervisor_read_round_trips_on_the_daemon_wire() {
        let run: DaemonRequest = serde_json::from_value(serde_json::json!({"type": "supervisorSetup",
            "request": {"action": "run", "importMemory": true, "projects": [{"name": "qa", "path": "/r"}]}}))
        .unwrap();
        assert!(matches!(
            &run,
            DaemonRequest::SupervisorSetup { request: SupervisorSetupAction::Run { import_memory: true, projects }, .. }
                if projects.len() == 1 && projects[0].path == "/r"
        ));
        for (action, wire) in [
            (SupervisorSetupAction::Status, "status"),
            (SupervisorSetupAction::AdoptAll, "adoptAll"),
        ] {
            let request = DaemonRequest::SupervisorSetup {
                request: action,
                supervisor_id: None,
            };
            assert_eq!(
                serde_json::to_value(&request).unwrap(),
                serde_json::json!({"type": "supervisorSetup", "request": {"action": wire}})
            );
        }
        let ok = DaemonResponse::SupervisorSetupOk {
            value: serde_json::json!({"nextAction": "none"}),
        };
        assert!(serde_json::to_string(&ok)
            .unwrap()
            .contains(r#""type":"supervisorSetupOk""#));

        let conversation = DaemonRequest::SupervisorReadV1 {
            request: SupervisorReadAction::Conversation {
                project_id: "p1".into(),
                after: Some(3),
            },
            supervisor_id: None,
        };
        assert_eq!(
            serde_json::to_value(&conversation).unwrap(),
            serde_json::json!({"type": "supervisorReadV1", "request": {"view": "conversation", "projectId": "p1", "after": 3}})
        );
        let memory: DaemonRequest = serde_json::from_value(
            serde_json::json!({"type": "supervisorReadV1", "request": {"view": "memory"}}),
        )
        .unwrap();
        assert!(matches!(
            memory,
            DaemonRequest::SupervisorReadV1 {
                request: SupervisorReadAction::Memory,
                ..
            }
        ));
        let first: DaemonRequest = serde_json::from_value(serde_json::json!(
            {"type": "supervisorReadV1", "request": {"view": "conversation", "projectId": "p1"}}
        ))
        .unwrap();
        assert!(matches!(
            first,
            DaemonRequest::SupervisorReadV1 {
                request: SupervisorReadAction::Conversation { after: None, .. },
                ..
            }
        ));
        let ok = DaemonResponse::SupervisorReadV1Ok {
            value: serde_json::json!({"next": 4}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(text.contains(r#""type":"supervisorReadV1Ok""#), "{text}");
    }

    #[test]
    fn the_supervisor_converse_round_trips_on_the_daemon_wire() {
        let request: DaemonRequest = serde_json::from_value(serde_json::json!(
            {"type": "supervisorConverseV1", "text": "hi", "requestId": "r1", "questionId": "q-123"}
        ))
        .unwrap();
        assert!(matches!(
            request,
            DaemonRequest::SupervisorConverseV1 { ref text, ref mentions, ref request_id, ref question_id, .. }
                if text == "hi" && mentions.is_empty() && request_id == "r1" && question_id.as_deref() == Some("q-123")
        ));
        let transcript: DaemonRequest = serde_json::from_value(serde_json::json!(
            {"type": "supervisorReadV1", "request": {"view": "transcript", "cursor": 4}}
        ))
        .unwrap();
        assert!(matches!(
            transcript,
            DaemonRequest::SupervisorReadV1 {
                request: SupervisorReadAction::Transcript { cursor: Some(4) },
                ..
            }
        ));
        let chat: DaemonRequest = serde_json::from_value(serde_json::json!(
            {"type": "supervisorChatV1", "op": {"op": "threadDetail", "threadId": "thr-1"}}
        ))
        .unwrap();
        assert!(matches!(
            chat,
            DaemonRequest::SupervisorChatV1 {
                op: ferryx_hub::supervisor_chat::ops::ChatOp::ThreadDetail { ref thread_id },
                ..
            } if thread_id == "thr-1"
        ));
        let explicit_default = DaemonRequest::SupervisorSnapshot {
            supervisor_id: Some("default".into()),
        };
        assert_eq!(
            serde_json::to_value(&explicit_default).unwrap(),
            serde_json::json!({"type": "supervisorSnapshot", "supervisorId": "default"})
        );
        assert_eq!(
            serde_json::to_value(&DaemonRequest::SupervisorSnapshot {
                supervisor_id: None
            })
            .unwrap(),
            serde_json::json!({"type": "supervisorSnapshot"})
        );
        let mut work_req = DaemonRequest::SupervisorHubStart {
            supervisor_id: Some("work".into()),
        };
        assert_eq!(work_req.supervisor_bot_scope(), Some(Some("work")));
        assert_eq!(work_req.supervisor_id(), Some("work"));
        work_req.set_supervisor_id(None);
        assert_eq!(work_req.supervisor_id(), None);
        let mut token = DaemonRequest::SupervisorChatToken {
            sha256: Some("ab".into()),
            supervisor_id: Some("work".into()),
        };
        assert_eq!(
            serde_json::to_value(&token).unwrap(),
            serde_json::json!({
                "type": "supervisorChatToken", "sha256": "ab", "supervisorId": "work"
            })
        );
        assert_eq!(token.supervisor_bot_scope(), Some(Some("work")));
        token.set_supervisor_id(None);
        assert_eq!(token.supervisor_bot_scope(), Some(None));
        assert!(
            DaemonRequest::AgentControl {
                host_id: None,
                request: crate::agent_control::AgentControlOp::List,
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: Some("work".into()),
            }
            .supervisor_bot_scope()
            .is_none(),
            "AgentControl carries a per-pane fence, not the machine's hosted hub scope"
        );
        let chat_ok = serde_json::to_string(&DaemonResponse::SupervisorChatOk {
            value: serde_json::json!({"threads": []}),
        })
        .unwrap();
        assert!(
            chat_ok.contains(r#""type":"supervisorChatOk""#),
            "{chat_ok}"
        );
        let ok = DaemonResponse::SupervisorConverseV1Ok {
            value: serde_json::json!({"replayed": false}),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(
            text.contains(r#""type":"supervisorConverseV1Ok""#),
            "{text}"
        );
    }

    #[test]
    fn a_reference_chat_file_request_and_reply_round_trip_on_the_daemon_wire() {
        let params = serde_json::json!({
            "name": "notes.txt",
            "mediaType": "text/plain",
            "sizeBytes": 4,
            "contentBase64": "bm90ZQ==",
        });
        let requests = [
            (
                DaemonRequest::ReferenceChatFile {
                    session_id: "daemon-session:abc".into(),
                    op: ReferenceChatFileOp::Stage {
                        params: params.clone(),
                    },
                },
                serde_json::json!({
                    "type": "referenceChatFile",
                    "sessionId": "daemon-session:abc",
                    "op": { "kind": "stage", "params": params },
                }),
            ),
            (
                DaemonRequest::ReferenceChatFile {
                    session_id: "daemon-session:abc".into(),
                    op: ReferenceChatFileOp::Remove {
                        attachment_id: "5d3f9f5e-8f7a-4f55-9c51-1f6f3f6f2a10".into(),
                    },
                },
                serde_json::json!({
                    "type": "referenceChatFile",
                    "sessionId": "daemon-session:abc",
                    "op": {
                        "kind": "remove",
                        "attachmentId": "5d3f9f5e-8f7a-4f55-9c51-1f6f3f6f2a10",
                    },
                }),
            ),
        ];
        for (request, wire) in requests {
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            let decoded: DaemonRequest = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }

        let staged = DesktopChatFileReply {
            status: 200,
            body: serde_json::json!({ "receipt": { "attachmentId": "a" }, "mentionText": "@a " }),
        };
        let removed = DesktopChatFileReply {
            status: 204,
            body: serde_json::Value::Null,
        };
        for reply in [Some(staged), Some(removed), None] {
            let response = DaemonResponse::ReferenceChatFileOk {
                reply: reply.clone(),
            };
            let wire = serde_json::to_value(&response).unwrap();
            assert_eq!(wire["type"], "referenceChatFileOk");
            assert_eq!(wire["reply"], serde_json::to_value(&reply).unwrap());
            let decoded: DaemonResponse = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
        // A daemon that has no proxy for the pane may omit the reply entirely.
        let bare = serde_json::json!({ "type": "referenceChatFileOk" });
        let bare: DaemonResponse = serde_json::from_value(bare).unwrap();
        let wire = serde_json::to_value(bare).unwrap();
        assert_eq!(wire["reply"], serde_json::Value::Null);
    }

    #[test]
    fn a_structured_chat_forward_request_and_reply_round_trip_on_the_daemon_wire() {
        let open: crate::structured_chat::StructuredChatRequest =
            serde_json::from_value(serde_json::json!({
                "op": "openForPane",
                "body": { "provider": "codex" },
            }))
            .unwrap();
        let turn: crate::structured_chat::StructuredChatRequest =
            serde_json::from_value(serde_json::json!({
                "op": "turn",
                "sessionId": "sc-1",
                "body": { "text": "hi" },
            }))
            .unwrap();
        let requests = [
            (
                DaemonRequest::StructuredChatForward {
                    route: StructuredChatRoute::Pane {
                        backend_session_id: "daemon-session:abc".into(),
                    },
                    request: open,
                },
                serde_json::json!({
                    "type": "structuredChatForward",
                    "route": { "pane": { "backendSessionId": "daemon-session:abc" } },
                    "request": { "op": "openForPane", "body": { "provider": "codex" } },
                }),
            ),
            (
                DaemonRequest::StructuredChatForward {
                    route: StructuredChatRoute::Host {
                        host_id: "host-1".into(),
                    },
                    request: turn,
                },
                serde_json::json!({
                    "type": "structuredChatForward",
                    "route": { "host": { "hostId": "host-1" } },
                    "request": { "op": "turn", "sessionId": "sc-1", "body": { "text": "hi" } },
                }),
            ),
        ];
        for (request, wire) in requests {
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            let decoded: DaemonRequest = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }

        let response = DaemonResponse::StructuredChatForwardOk {
            host_id: "host-1".into(),
            status: 410,
            body: serde_json::json!({ "error": { "code": "TARGET_EXPIRED" } }),
        };
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "type": "structuredChatForwardOk",
                "hostId": "host-1",
                "status": 410,
                "body": { "error": { "code": "TARGET_EXPIRED" } },
            })
        );
        let decoded: DaemonResponse = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
    }

    #[test]
    fn upload_clipboard_image_protocol_round_trip() {
        let req = DaemonRequest::UploadClipboardImage {
            file_name: "screenshot.png".to_string(),
            data: b"fake-png-payload".to_vec(),
        };
        let json = serde_json::to_string(&req).expect("serialize request");
        assert!(
            json.contains(r#""type":"uploadClipboardImage""#),
            "expected camelCase type: {json}"
        );
        assert!(
            json.contains(r#""fileName":"screenshot.png""#),
            "expected camelCase fileName: {json}"
        );
        assert!(
            !json.contains('['),
            "data must be base64-encoded, not number array: {json}"
        );

        let decoded: DaemonRequest = serde_json::from_str(&json).expect("deserialize request");
        match decoded {
            DaemonRequest::UploadClipboardImage { file_name, data } => {
                assert_eq!(file_name, "screenshot.png");
                assert_eq!(data, b"fake-png-payload");
            }
            _ => panic!("unexpected variant"),
        }

        let resp = DaemonResponse::UploadClipboardImageOk {
            remote_path: "/tmp/ferryx-paste/screenshot.png".to_string(),
            byte_length: 16,
        };
        let resp_json = serde_json::to_string(&resp).expect("serialize response");
        assert!(
            resp_json.contains(r#""type":"uploadClipboardImageOk""#),
            "expected camelCase response type: {resp_json}"
        );
        assert!(
            resp_json.contains(r#""remotePath":""#),
            "expected camelCase remotePath: {resp_json}"
        );
        assert!(
            resp_json.contains(r#""byteLength":16"#),
            "expected camelCase byteLength: {resp_json}"
        );

        let decoded_resp: DaemonResponse =
            serde_json::from_str(&resp_json).expect("deserialize response");
        match decoded_resp {
            DaemonResponse::UploadClipboardImageOk {
                remote_path,
                byte_length,
            } => {
                assert_eq!(remote_path, "/tmp/ferryx-paste/screenshot.png");
                assert_eq!(byte_length, 16);
            }
            _ => panic!("unexpected response variant"),
        }
    }

    #[test]
    fn retry_paired_session_protocol_round_trip_preserves_tuple_and_exclusive_outcomes() {
        let request = DaemonRequest::RetryPairedSession {
            backend_session_id: "daemon-session:host/session".into(),
            daemon_epoch: "10".into(),
            incarnation: "actor-incarnation".into(),
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["type"], "retryPairedSession");
        assert_eq!(json["backendSessionId"], "daemon-session:host/session");
        assert_eq!(json["daemonEpoch"], "10");
        assert_eq!(json["incarnation"], "actor-incarnation");
        let decoded: DaemonRequest = serde_json::from_value(json).unwrap();
        assert!(
            matches!(decoded, DaemonRequest::RetryPairedSession { backend_session_id, daemon_epoch, incarnation }
            if backend_session_id == "daemon-session:host/session" && daemon_epoch == "10" && incarnation == "actor-incarnation")
        );

        let response = DaemonResponse::RetryPairedSessionResult {
            admitted: false,
            owner_unavailable: false,
            stale_tuple: true,
            blocked: false,
            affirmative_exit: false,
            blocked_code: None,
        };
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["type"], "retryPairedSessionResult");
        assert_eq!(value["staleTuple"], true);
        // No block happened, so no reason is invented on the wire.
        assert!(value.get("blockedCode").is_none());

        let blocked = DaemonResponse::RetryPairedSessionResult {
            admitted: false,
            owner_unavailable: false,
            stale_tuple: false,
            blocked: true,
            affirmative_exit: false,
            blocked_code: Some("PAIRED_HOST_UNAUTHORIZED".into()),
        };
        let value = serde_json::to_value(blocked).unwrap();
        assert_eq!(value["blocked"], true);
        assert_eq!(value["blockedCode"], "PAIRED_HOST_UNAUTHORIZED");
    }

    #[test]
    fn binary_attach_fields_are_optional_and_omitted_when_false() {
        // An N-1 client never sends `binaryOutput`; a new daemon decodes it as a JSON attach.
        let legacy: DaemonRequest =
            serde_json::from_str(r#"{"type":"attach","sessionId":"s","afterSequence":null}"#)
                .unwrap();
        assert!(matches!(
            legacy,
            DaemonRequest::Attach {
                binary_output: false,
                control_only: false,
                history_as_segments: false,
                ..
            }
        ));
        let plain = DaemonRequest::Attach {
            session_id: "s".into(),
            after_sequence: None,
            control_only: false,
            binary_output: false,
            handles_vt_queries: false,
            history_as_segments: false,
        };
        let plain_wire = serde_json::to_string(&plain).unwrap();
        assert!(!plain_wire.contains("binaryOutput"), "{plain_wire}");
        assert!(!plain_wire.contains("historyAsSegments"), "{plain_wire}");
        let binary = DaemonRequest::Attach {
            session_id: "s".into(),
            after_sequence: Some(3),
            control_only: false,
            binary_output: true,
            handles_vt_queries: false,
            history_as_segments: false,
        };
        let wire = serde_json::to_string(&binary).unwrap();
        assert!(wire.contains(r#""binaryOutput":true"#), "{wire}");
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&wire).unwrap(),
            DaemonRequest::Attach {
                binary_output: true,
                ..
            }
        ));
        let segmented = DaemonRequest::Attach {
            session_id: "s".into(),
            after_sequence: None,
            control_only: false,
            binary_output: true,
            handles_vt_queries: false,
            history_as_segments: true,
        };
        let wire = serde_json::to_string(&segmented).unwrap();
        assert!(wire.contains(r#""historyAsSegments":true"#), "{wire}");
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&wire).unwrap(),
            DaemonRequest::Attach {
                history_as_segments: true,
                ..
            }
        ));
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

    fn decode_all(wire: &[u8], session_id: &str) -> Vec<DaemonStreamMessage<'static>> {
        let mut frames = BytesMut::from(wire);
        let mut messages = Vec::new();
        while !frames.is_empty() {
            match decode_binary_stream_frame(&mut frames, session_id).expect("complete frame") {
                DaemonStreamRead::Message(message) => messages.push(message),
                other => panic!("unexpected read: {other:?}"),
            }
        }
        messages
    }

    #[test]
    fn binary_stream_round_trips_output_gap_lag_and_exit() {
        let payload: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        let messages = vec![
            DaemonStreamMessage::Output {
                session_id: Cow::Borrowed("s1"),
                sequence: 7,
                data: Bytes::from(payload.clone()),
                metrics_read_unix_micros: None,
            },
            DaemonStreamMessage::Output {
                session_id: Cow::Borrowed("s1"),
                sequence: 8,
                data: Bytes::from_static(b"\n\x1b[0m{\"type\":\"exit\"}\n"),
                metrics_read_unix_micros: Some(1_700_000_000_123_456),
            },
            DaemonStreamMessage::Gap {
                session_id: Cow::Borrowed("s1"),
                requested_after_sequence: 8,
                available_from_sequence: 12,
            },
            DaemonStreamMessage::Lagged {
                session_id: Cow::Borrowed("s1"),
                requested_after_sequence: 12,
                available_from_sequence: 13,
                start_sequence: Some(13),
                end_sequence: Some(20),
                history: Bytes::from_static(b"replayed"),
                segments: Vec::new(),
                replay_is_delta: Some(false),
            },
            DaemonStreamMessage::Exit {
                session_id: Cow::Borrowed("s1"),
                exit_code: Some(3),
                incarnation: Some(Cow::Borrowed("inc-1")),
            },
        ];
        let mut wire = Vec::new();
        for message in &messages {
            encode_daemon_stream_message(message, true, &mut wire).unwrap();
        }
        // Output is raw: the 70 000 payload bytes cost 70 000 wire bytes plus one header, not base64.
        let first_len = BINARY_STREAM_HEADER_BYTES + payload.len();
        assert_eq!(wire[0], BINARY_STREAM_KIND_OUTPUT);
        assert_eq!(
            &wire[BINARY_STREAM_HEADER_BYTES..first_len],
            payload.as_slice()
        );
        assert_eq!(decode_all(&wire, "s1"), messages);
        // Every prefix shorter than the whole first frame is incomplete, never a wrong message,
        // and leaves the buffered bytes for the read that completes it.
        for cut in [
            0,
            1,
            BINARY_STREAM_HEADER_BYTES - 1,
            BINARY_STREAM_HEADER_BYTES,
            first_len - 1,
        ] {
            let mut frames = BytesMut::from(&wire[..cut]);
            assert!(
                decode_binary_stream_frame(&mut frames, "s1").is_none(),
                "cut at {cut}"
            );
            assert_eq!(frames.len(), cut);
        }
    }

    #[test]
    fn binary_output_payloads_share_the_read_buffer() {
        let mut wire = Vec::new();
        for (sequence, data) in [(1, b"first".as_slice()), (2, b"second".as_slice())] {
            let message = DaemonStreamMessage::Output {
                session_id: Cow::Borrowed("s"),
                sequence,
                data: Bytes::copy_from_slice(data),
                metrics_read_unix_micros: None,
            };
            encode_daemon_stream_message(&message, true, &mut wire).unwrap();
        }
        let mut frames = BytesMut::from(wire.as_slice());
        let base = frames.as_ptr() as usize;
        let end = base + frames.len();
        for expected in [b"first".as_slice(), b"second".as_slice()] {
            let Some(DaemonStreamRead::Message(DaemonStreamMessage::Output { data, .. })) =
                decode_binary_stream_frame(&mut frames, "s")
            else {
                panic!("output frame");
            };
            assert_eq!(data.as_ref(), expected);
            let at = data.as_ptr() as usize;
            assert!(
                (base..end).contains(&at),
                "payload copied out of the read buffer"
            );
        }
    }

    #[test]
    fn binary_stream_skips_a_frame_of_unknown_kind() {
        let mut wire = Vec::new();
        push_binary_stream_header(&mut wire, 9, 0, 0, 3);
        wire.extend_from_slice(b"???");
        let exit = DaemonStreamMessage::Exit {
            session_id: Cow::Borrowed("s"),
            exit_code: None,
            incarnation: None,
        };
        encode_daemon_stream_message(&exit, true, &mut wire).unwrap();
        let mut frames = BytesMut::from(wire.as_slice());
        let read = decode_binary_stream_frame(&mut frames, "s").unwrap();
        assert!(matches!(read, DaemonStreamRead::Unrecognized));
        assert_eq!(wire.len() - frames.len(), BINARY_STREAM_HEADER_BYTES + 3);
        assert_eq!(decode_all(&frames, "s"), vec![exit]);
    }

    #[tokio::test]
    async fn stream_reader_decodes_both_framings_and_reports_a_truncated_frame_as_end() {
        let messages = vec![
            DaemonStreamMessage::Output {
                session_id: Cow::Borrowed("s"),
                sequence: 1,
                data: Bytes::from_static(b"hello"),
                metrics_read_unix_micros: Some(5),
            },
            DaemonStreamMessage::Exit {
                session_id: Cow::Borrowed("s"),
                exit_code: Some(0),
                incarnation: None,
            },
        ];
        for binary in [false, true] {
            let mut wire = Vec::new();
            for message in &messages {
                encode_daemon_stream_message(message, binary, &mut wire).unwrap();
            }
            let mut reader = tokio::io::BufReader::new(wire.as_slice());
            let mut decoder = DaemonStreamDecoder::new(binary, "s");
            for expected in &messages {
                match decoder.read(&mut reader).await.unwrap() {
                    DaemonStreamRead::Message(message) => {
                        assert_eq!(&message, expected, "binary={binary}")
                    }
                    other => panic!("binary={binary}: {other:?}"),
                }
            }
            assert!(matches!(
                decoder.read(&mut reader).await.unwrap(),
                DaemonStreamRead::End
            ));
            if binary {
                let truncated = &wire[..wire.len() - 1];
                let mut reader = tokio::io::BufReader::new(truncated);
                let mut decoder = DaemonStreamDecoder::new(true, "s");
                assert!(matches!(
                    decoder.read(&mut reader).await.unwrap(),
                    DaemonStreamRead::Message(_)
                ));
                assert!(matches!(
                    decoder.read(&mut reader).await.unwrap(),
                    DaemonStreamRead::End
                ));
            }
        }
    }

    #[test]
    fn test_daemon_stream_message_compact_base64_encoding() {
        let output = DaemonStreamMessage::Output {
            session_id: Cow::Borrowed("s1"),
            sequence: 42,
            data: Bytes::from_static(b"hello world"),
            metrics_read_unix_micros: None,
        };
        let json = serde_json::to_string(&output).expect("serialize output");

        assert!(
            !json.contains('['),
            "Stream output must not contain JSON number arrays: {json}"
        );
        assert!(
            json.contains(r#""data":"aGVsbG8gd29ybGQ=""#),
            "Expected base64-encoded string for data: {json}"
        );
        assert!(
            json.contains(r#""sessionId":"s1""#),
            "Expected camelCase sessionId: {json}"
        );
        assert!(
            json.contains(r#""sequence":42"#),
            "Expected sequence 42: {json}"
        );
        assert!(
            !json.contains("metricsReadUnixMicros"),
            "Disabled metrics metadata must not alter the daemon wire frame: {json}"
        );

        let deserialized: DaemonStreamMessage =
            serde_json::from_str(&json).expect("deserialize output");
        match deserialized {
            DaemonStreamMessage::Output {
                session_id,
                sequence,
                data,
                metrics_read_unix_micros,
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(sequence, 42);
                assert_eq!(&data[..], b"hello world");
                assert_eq!(metrics_read_unix_micros, None);
            }
            _ => panic!("Expected Output variant"),
        }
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
    fn agent_state_stream_serializes_authoritative_provider_session() {
        // Given: a provider-authored session reference on an agent state frame.
        let message = DaemonStreamMessage::AgentState {
            session_id: Cow::Borrowed("pty-1"),
            state: Cow::Borrowed("working"),
            agent: Some(Cow::Borrowed("omo")),
            detail: None,
            provider_session: Some(AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: "provider-1".to_string(),
                transcript_path: None,
            }),
            is_snapshot: false,
            origin: AgentStateOrigin::Agent,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        };

        // When: serialized through the production framing contract.
        let frame = encode_daemon_stream_frame(&message).expect("encode frame");

        // Then: the structured provider reference is present in the snapshot.
        assert_eq!(
            frame,
            "{\"type\":\"agentState\",\"sessionId\":\"pty-1\",\"state\":\"working\",\"agent\":\"omo\",\"providerSession\":{\"key\":\"session_id\",\"id\":\"provider-1\"}}\n"
        );
    }

    #[test]
    fn agent_state_snapshot_flag_is_backward_compatible() {
        let old_frame = r#"{"type":"agentState","sessionId":"pty-1","state":"idle"}"#;
        let decoded = decode_daemon_stream_frame(old_frame).expect("decode old peer frame");
        assert!(matches!(
            decoded,
            DaemonStreamMessage::AgentState {
                is_snapshot: false,
                ..
            }
        ));

        let live = DaemonStreamMessage::AgentState {
            session_id: Cow::Borrowed("pty-1"),
            state: Cow::Borrowed("blocked"),
            agent: None,
            provider_session: None,
            detail: None,
            is_snapshot: false,
            origin: AgentStateOrigin::Agent,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        };
        assert_eq!(
            encode_daemon_stream_frame(&live).expect("encode live frame"),
            "{\"type\":\"agentState\",\"sessionId\":\"pty-1\",\"state\":\"blocked\"}\n"
        );
    }

    #[test]
    fn agent_state_snapshot_flag_survives_wire_roundtrip() {
        let frame = r#"{"type":"agentState","sessionId":"pty-1","state":"idle","isSnapshot":true}"#;
        let decoded = decode_daemon_stream_frame(frame).expect("decode snapshot frame");
        let encoded = encode_daemon_stream_frame(&decoded).expect("re-encode snapshot frame");
        let value: serde_json::Value = serde_json::from_str(encoded.trim()).expect("snapshot json");

        assert_eq!(value["isSnapshot"], true);
    }

    #[test]
    fn agent_state_origin_defaults_to_self_reported_and_survives_the_wire() {
        // A peer predating the origin field sends no origin. That frame is ambiguous (the old
        // daemon emitted plain `idle` for releases too), and decodes to the conservative default.
        let legacy = r#"{"type":"agentState","sessionId":"pty-1","state":"idle"}"#;
        assert!(matches!(
            decode_daemon_stream_frame(legacy).expect("decode legacy frame"),
            DaemonStreamMessage::AgentState {
                origin: AgentStateOrigin::Agent,
                ..
            }
        ));
        // A self-reported frame stays byte-identical so old peers keep parsing it.
        assert_eq!(
            encode_daemon_stream_frame(&DaemonStreamMessage::AgentState {
                session_id: Cow::Borrowed("pty-1"),
                state: Cow::Borrowed("idle"),
                agent: None,
                provider_session: None,
                detail: None,
                is_snapshot: false,
                origin: AgentStateOrigin::Agent,
                state_source: None,
                outcome: None,
                kind: None,
                last_action: None,
            })
            .expect("encode self-reported frame"),
            "{\"type\":\"agentState\",\"sessionId\":\"pty-1\",\"state\":\"idle\"}\n"
        );

        // A process-evidence release must be distinguishable from an agent's own idle report,
        // otherwise a consumer cannot tell "agent left" from "agent is between turns".
        let release = encode_daemon_stream_frame(&DaemonStreamMessage::AgentState {
            session_id: Cow::Borrowed("pty-1"),
            state: Cow::Borrowed("idle"),
            agent: None,
            provider_session: None,
            detail: None,
            is_snapshot: false,
            origin: AgentStateOrigin::ProcessReleased,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        })
        .expect("encode release frame");
        assert!(
            release.contains("\"origin\":\"processReleased\""),
            "release frames must carry their origin: {release}"
        );
        assert!(matches!(
            decode_daemon_stream_frame(&release).expect("decode release frame"),
            DaemonStreamMessage::AgentState {
                origin: AgentStateOrigin::ProcessReleased,
                ..
            }
        ));
    }

    fn protocol_frame(state: &'static str) -> DaemonStreamMessage<'static> {
        DaemonStreamMessage::AgentState {
            session_id: Cow::Borrowed("pty-1"),
            state: Cow::Borrowed(state),
            agent: Some(Cow::Borrowed("claude")),
            provider_session: None,
            detail: Some(Cow::Borrowed("Allow edit?")),
            is_snapshot: false,
            origin: AgentStateOrigin::Protocol,
            state_source: AgentStateOrigin::Protocol.wire_source(),
            outcome: Some(AgentOutcome::Done),
            kind: Some(AgentBlockedKind::Permission),
            last_action: None,
        }
    }

    #[test]
    fn a_protocol_frame_round_trips_its_new_fields_without_a_new_origin_on_the_wire() {
        let frame = encode_daemon_stream_frame(&protocol_frame("idle")).expect("encode");
        let value: serde_json::Value = serde_json::from_str(frame.trim()).unwrap();
        assert!(
            value.get("origin").is_none(),
            "protocol must not put a new origin on the wire: {frame}"
        );
        assert_eq!(value["stateSource"], "protocol");
        assert_eq!(value["outcome"], "done");
        assert_eq!(value["kind"], "permission");
        match decode_daemon_stream_frame(&frame).expect("decode") {
            DaemonStreamMessage::AgentState {
                origin,
                state_source,
                outcome,
                kind,
                ..
            } => {
                assert_eq!(
                    AgentStateOrigin::from_wire(origin, state_source),
                    AgentStateOrigin::Protocol
                );
                assert_eq!(outcome, Some(AgentOutcome::Done));
                assert_eq!(kind, Some(AgentBlockedKind::Permission));
            }
            other => panic!("{other:?}"),
        }
        // Without the new fields the frame is byte-identical to the pre-change encoding.
        let plain = DaemonStreamMessage::AgentState {
            session_id: Cow::Borrowed("pty-1"),
            state: Cow::Borrowed("idle"),
            agent: None,
            provider_session: None,
            detail: None,
            is_snapshot: false,
            origin: AgentStateOrigin::Agent,
            state_source: None,
            outcome: None,
            kind: None,
            last_action: None,
        };
        let encoded = encode_daemon_stream_frame(&plain).unwrap();
        assert_eq!(
            encoded,
            "{\"type\":\"agentState\",\"sessionId\":\"pty-1\",\"state\":\"idle\"}\n"
        );
        assert_eq!(decode_daemon_stream_frame(&encoded).unwrap(), plain);
    }

    #[test]
    fn an_old_frame_without_the_new_fields_decodes() {
        let old = r#"{"type":"agentState","sessionId":"pty-1","state":"blocked","detail":"q","origin":"processReleased"}"#;
        match decode_daemon_stream_frame(old).expect("decode old frame") {
            DaemonStreamMessage::AgentState {
                origin,
                state_source,
                outcome,
                kind,
                ..
            } => {
                assert_eq!(origin, AgentStateOrigin::ProcessReleased);
                assert_eq!((state_source, outcome, kind), (None, None, None));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unknown_origin_and_field_values_from_a_newer_peer_do_not_fail_the_frame() {
        let newer = r#"{"type":"agentState","sessionId":"pty-1","state":"idle","origin":"somethingNew","stateSource":"later","outcome":"cancelled","kind":"payment"}"#;
        match decode_daemon_stream_frame(newer).expect("decode newer frame") {
            DaemonStreamMessage::AgentState {
                origin,
                state_source,
                outcome,
                kind,
                ..
            } => {
                assert_eq!(origin, AgentStateOrigin::Agent);
                assert_eq!((state_source, outcome, kind), (None, None, None));
            }
            other => panic!("{other:?}"),
        }
        // `protocol` is never a wire origin, so a frame naming it gets the same fallback.
        let named =
            r#"{"type":"agentState","sessionId":"pty-1","state":"idle","origin":"protocol"}"#;
        assert!(matches!(
            decode_daemon_stream_frame(named).unwrap(),
            DaemonStreamMessage::AgentState {
                origin: AgentStateOrigin::Agent,
                ..
            }
        ));
    }

    /// The `AgentState` frame exactly as builds before the protocol origin decoded it.
    #[derive(Debug, Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase")]
    enum PreProtocolStreamMessage {
        #[serde(rename_all = "camelCase")]
        AgentState {
            session_id: String,
            state: String,
            #[serde(default)]
            agent: Option<String>,
            #[serde(default)]
            detail: Option<String>,
            #[serde(default)]
            is_snapshot: bool,
            #[serde(default)]
            origin: PreProtocolOrigin,
        },
    }

    #[derive(Debug, Default, PartialEq, Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum PreProtocolOrigin {
        #[default]
        Agent,
        ProcessReleased,
        ProcessObserved,
        ProcessDiscovered,
        ManualReset,
    }

    #[test]
    fn an_older_peer_decodes_a_protocol_frame_as_a_self_report() {
        for state in ["working", "blocked", "idle"] {
            let frame = encode_daemon_stream_frame(&protocol_frame(state)).unwrap();
            let PreProtocolStreamMessage::AgentState {
                session_id,
                state: decoded,
                agent,
                detail,
                is_snapshot,
                origin,
            } = serde_json::from_str(frame.trim()).expect("older peer decodes the new frame");
            assert_eq!((session_id.as_str(), decoded.as_str()), ("pty-1", state));
            assert_eq!(agent.as_deref(), Some("claude"));
            assert_eq!(detail.as_deref(), Some("Allow edit?"));
            assert!(!is_snapshot);
            assert_eq!(origin, PreProtocolOrigin::Agent);
        }
    }

    #[test]
    fn last_action_round_trips_and_older_peers_still_decode_the_frame() {
        let mut frame = protocol_frame("working");
        if let DaemonStreamMessage::AgentState { last_action, .. } = &mut frame {
            *last_action = Some(Cow::Borrowed("Edited auth.rs"));
        }
        let encoded = encode_daemon_stream_frame(&frame).unwrap();
        let value: serde_json::Value = serde_json::from_str(encoded.trim()).unwrap();
        assert_eq!(value["lastAction"], "Edited auth.rs");
        // A protocol report travels as the wire-default origin plus `stateSource`; the consumer
        // restores it with `from_wire` (see the round-trip test above).
        let DaemonStreamMessage::AgentState {
            origin,
            state_source,
            last_action,
            ..
        } = decode_daemon_stream_frame(&encoded).unwrap()
        else {
            panic!("an agentState frame decodes as one");
        };
        assert_eq!(
            AgentStateOrigin::from_wire(origin, state_source),
            AgentStateOrigin::Protocol
        );
        assert_eq!(last_action.as_deref(), Some("Edited auth.rs"));
        let PreProtocolStreamMessage::AgentState { state, .. } =
            serde_json::from_str(encoded.trim()).expect("older peer ignores lastAction");
        assert_eq!(state, "working");
        // A frame from an older producer has no action.
        let old = r#"{"type":"agentState","sessionId":"pty-1","state":"idle"}"#;
        assert!(matches!(
            decode_daemon_stream_frame(old).unwrap(),
            DaemonStreamMessage::AgentState {
                last_action: None,
                ..
            }
        ));
    }

    #[test]
    fn a_protocol_report_claims_activity_and_outranks_the_screen() {
        assert!(AgentStateOrigin::Protocol.claims_activity());
        assert!(!AgentStateOrigin::Protocol.is_self_reported());
        assert!(AgentStateOrigin::Protocol.is_provider_report());
        assert!(AgentStateOrigin::Protocol.is_wire_default());
        assert_eq!(AgentStateOrigin::Agent.wire_source(), None);
        assert_eq!(
            AgentStateOrigin::from_wire(
                AgentStateOrigin::ProcessReleased,
                Some(AgentStateWireSource::Protocol)
            ),
            AgentStateOrigin::ProcessReleased,
            "only the wire default is reinterpreted"
        );
    }

    #[test]
    fn test_daemon_stream_message_gap_roundtrip() {
        let gap = DaemonStreamMessage::Gap {
            session_id: Cow::Borrowed("s_gap"),
            requested_after_sequence: 10,
            available_from_sequence: 50,
        };
        let json = serde_json::to_string(&gap).expect("serialize gap");
        assert!(json.contains(r#""type":"gap""#));
        assert!(json.contains(r#""sessionId":"s_gap""#));
        assert!(json.contains(r#""requestedAfterSequence":10"#));
        assert!(json.contains(r#""availableFromSequence":50"#));

        let deserialized: DaemonStreamMessage =
            serde_json::from_str(&json).expect("deserialize gap");
        assert_eq!(
            deserialized,
            DaemonStreamMessage::Gap {
                session_id: Cow::Owned("s_gap".to_string()),
                requested_after_sequence: 10,
                available_from_sequence: 50,
            }
        );
    }

    #[test]
    fn test_daemon_stream_message_lagged_with_replay_gap_roundtrip() {
        let replay = DaemonStreamMessage::Lagged {
            session_id: Cow::Borrowed("s2"),
            requested_after_sequence: 10,
            available_from_sequence: 35,
            start_sequence: Some(35),
            end_sequence: Some(100),
            history: bytes::Bytes::from_static(b"history bytes"),
            segments: Vec::new(),
            replay_is_delta: Some(false),
        };
        let json = serde_json::to_string(&replay).expect("serialize replay gap");
        assert!(!json.contains('['));
        assert!(json.contains(r#""type":"replayGap""#));
        assert!(json.contains(r#""history":"aGlzdG9yeSBieXRlcw==""#));
        assert!(json.contains(r#""sessionId":"s2""#));
        assert!(json.contains(r#""requestedAfterSequence":10"#));
        assert!(json.contains(r#""availableFromSequence":35"#));
        assert!(json.contains(r#""startSequence":35"#));
        assert!(json.contains(r#""endSequence":100"#));

        let deserialized: DaemonStreamMessage =
            serde_json::from_str(&json).expect("deserialize replay gap");
        assert_eq!(deserialized, replay);
    }

    #[test]
    fn test_daemon_stream_message_lagged_replay_is_delta_wire_states() {
        let frame = |replay_is_delta| DaemonStreamMessage::Lagged {
            session_id: Cow::Borrowed("s3"),
            requested_after_sequence: 4,
            available_from_sequence: 5,
            start_sequence: Some(5),
            end_sequence: Some(6),
            history: bytes::Bytes::from_static(b"delta"),
            segments: Vec::new(),
            replay_is_delta,
        };

        let absent = serde_json::to_string(&frame(None)).expect("serialize absent marker");
        assert!(
            !absent.contains("replayIsDelta"),
            "an absent marker must stay off the wire so legacy peers parse it unchanged: {absent}"
        );
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage>(&absent).expect("parse absent marker"),
            frame(None)
        );

        let delta = serde_json::to_string(&frame(Some(true))).expect("serialize delta marker");
        assert!(delta.contains(r#""replayIsDelta":true"#));
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage>(&delta).expect("parse delta marker"),
            frame(Some(true))
        );

        let gap = serde_json::to_string(&frame(Some(false))).expect("serialize gap marker");
        assert!(gap.contains(r#""replayIsDelta":false"#));
        assert_eq!(
            serde_json::from_str::<DaemonStreamMessage>(&gap).expect("parse gap marker"),
            frame(Some(false))
        );
    }

    #[test]
    fn test_legacy_lagged_payload_without_marker_parses_as_absent() {
        let legacy = r#"{"type":"replayGap","sessionId":"s4","requestedAfterSequence":1,"availableFromSequence":2,"startSequence":2,"endSequence":3,"history":"aGk="}"#;
        let parsed: DaemonStreamMessage =
            serde_json::from_str(legacy).expect("legacy payload remains parseable");
        match parsed {
            DaemonStreamMessage::Lagged {
                replay_is_delta, ..
            } => assert_eq!(
                replay_is_delta, None,
                "a producer that never sets the marker must not be read as proving a delta"
            ),
            other => panic!("expected a Lagged frame, got {other:?}"),
        }
    }

    #[test]
    fn test_protocol_mismatch_response_is_typed() {
        let response = DaemonResponse::ProtocolMismatch {
            expected_version: DAEMON_PROTOCOL_VERSION,
            received_version: 99,
        };
        let json = serde_json::to_string(&response).expect("serialize mismatch");
        assert!(json.contains(r#""type":"protocolMismatch""#));
        assert!(json.contains(&format!(r#""expectedVersion":{DAEMON_PROTOCOL_VERSION}"#)));
        assert!(json.contains(r#""receivedVersion":99"#));
    }

    #[test]
    fn test_register_workspace_and_remote_commands_serde() {
        let reg_req = DaemonRequest::RegisterWorkspace {
            workspace_id: "ws-123".to_string(),
            repo_root: "/path/to/repo".to_string(),
        };
        let reg_json = serde_json::to_string(&reg_req).expect("serialize register");
        assert!(reg_json.contains(r#""workspaceId":"ws-123""#));
        assert!(reg_json.contains(r#""repoRoot":"/path/to/repo""#));

        let remote_status_resp = DaemonResponse::RemoteStatusOk {
            status: DaemonRemoteStatus {
                mode: RemoteNetworkMode::LocalNetwork,
                port: 43821,
                allow_control: true,
                is_running: true,
                bound_address: Some("0.0.0.0:43821".to_string()),
                relay_url: None,
                machine_id: None,
                relay_connected: None,
                relay_health: Default::default(),
                control_channel_connected: None,
                gate_status: None,
                gate_reason: None,
                insecure_modes: Vec::new(),
                token_configured: false,
                pairing_window: None,
                published_origins: Vec::new(),
            },
        };
        let status_json = serde_json::to_string(&remote_status_resp).expect("serialize status");
        assert!(status_json.contains(r#""isRunning":true"#));
        assert!(status_json.contains(r#""boundAddress":"0.0.0.0:43821""#));

        let pair_resp = DaemonResponse::RemotePairingCodeOk {
            code: "123456".to_string(),
            pairing_token: None,
            machine_id: None,
            relay_url: None,
        };
        let pair_json = serde_json::to_string(&pair_resp).expect("serialize pair code");
        assert!(pair_json.contains(r#""code":"123456""#));
    }

    #[test]
    fn paste_write_is_additive_and_legacy_write_payload_is_unchanged() {
        let legacy = serde_json::json!({"type":"write", "sessionId":"term-1", "data":"Aw=="});
        let decoded: DaemonRequest = serde_json::from_value(legacy.clone()).expect("legacy write");
        assert!(matches!(&decoded, DaemonRequest::Write { data, .. } if data == &[3]));
        assert_eq!(serde_json::to_value(decoded).expect("encode write"), legacy);

        let chunk = serde_json::json!({"type":"pasteWrite", "sessionId":"term-1", "pasteId":"p-1", "data":"eHg="});
        let decoded: DaemonRequest = serde_json::from_value(chunk).expect("paste chunk");
        assert!(
            matches!(&decoded, DaemonRequest::PasteWrite { paste_id, data, final_chunk: false, .. }
            if paste_id == "p-1" && data == b"xx")
        );
        let cancel = DaemonRequest::CancelPaste {
            session_id: "term-1".into(),
            paste_id: "p-1".into(),
        };
        assert_eq!(
            serde_json::to_value(&cancel).unwrap(),
            serde_json::json!({"type":"cancelPaste", "sessionId":"term-1", "pasteId":"p-1"})
        );
        let ok = DaemonResponse::CancelPasteOk {
            found: true,
            bytes_written: 70000,
            settled: true,
        };
        let wire = serde_json::to_value(&ok).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type":"cancelPasteOk", "found":true, "bytesWritten":70000, "settled":true})
        );
        assert!(matches!(
            serde_json::from_value(wire).unwrap(),
            DaemonResponse::CancelPasteOk {
                found: true,
                bytes_written: 70000,
                settled: true
            }
        ));
    }

    #[test]
    fn test_daemon_request_write_and_response_attach_base64() {
        let write_req = DaemonRequest::Write {
            session_id: "term-1".to_string(),
            data: b"ls -la\n".to_vec(),
        };
        let json = serde_json::to_string(&write_req).expect("serialize write");
        assert!(!json.contains('['));
        assert!(json.contains(r#""data":"bHMgLWxhCg==""#));
        assert!(json.contains(r#""sessionId":"term-1""#));

        let deserialized_req: DaemonRequest =
            serde_json::from_str(&json).expect("deserialize write");
        match deserialized_req {
            DaemonRequest::Write { session_id, data } => {
                assert_eq!(session_id, "term-1");
                assert_eq!(data, b"ls -la\n");
            }
            _ => panic!("Expected Write variant"),
        }

        let attach_resp = DaemonResponse::AttachOk {
            epoch: 12345,
            session_id: "term-1".to_string(),
            start_sequence: Some(1),
            end_sequence: Some(10),
            gap: None,
            history: bytes::Bytes::from(b"initial prompt $ ".to_vec()),
            pty_cols: None,
            pty_rows: None,
            history_segments: Vec::new(),
            remote_generation: None,
            binary_output: false,
            vt_query_ownership: VtQueryOwnership::Client,
        };
        let resp_json = serde_json::to_string(&attach_resp).expect("serialize attach resp");
        assert!(!resp_json.contains('['));
        assert!(resp_json.contains(r#""history":"aW5pdGlhbCBwcm9tcHQgJCA=""#));
        assert!(resp_json.contains(r#""epoch":12345"#));
        assert!(resp_json.contains(r#""sessionId":"term-1""#));

        let deserialized_resp: DaemonResponse =
            serde_json::from_str(&resp_json).expect("deserialize attach resp");
        match deserialized_resp {
            DaemonResponse::AttachOk {
                epoch,
                session_id,
                start_sequence,
                end_sequence,
                gap,
                history,
                pty_cols,
                pty_rows,
                history_segments,
                remote_generation,
                binary_output,
                vt_query_ownership,
            } => {
                assert_eq!(epoch, 12345);
                assert_eq!(session_id, "term-1");
                assert_eq!(start_sequence, Some(1));
                assert_eq!(end_sequence, Some(10));
                assert!(gap.is_none());
                assert_eq!(history.as_ref(), b"initial prompt $ ");
                assert_eq!(pty_cols, None);
                assert_eq!(pty_rows, None);
                assert_eq!(history_segments, Vec::<HistorySegmentWire>::new());
                assert_eq!(remote_generation, None);
                assert!(!binary_output);
                assert_eq!(vt_query_ownership, VtQueryOwnership::Client);
            }
            _ => panic!("Expected AttachOk variant"),
        }

        // Serde skew test: deserializing legacy AttachOk JSON without ptyCols/ptyRows defaults to None
        let legacy_json = r#"{"type":"attachOk","epoch":12345,"sessionId":"term-1","startSequence":1,"endSequence":10,"gap":null,"history":"aW5pdGlhbCBwcm9tcHQgJCA="}"#;
        let legacy_deserialized: DaemonResponse =
            serde_json::from_str(legacy_json).expect("deserialize legacy attach resp");
        match legacy_deserialized {
            DaemonResponse::AttachOk {
                epoch,
                session_id,
                start_sequence,
                end_sequence,
                gap,
                history,
                pty_cols,
                pty_rows,
                history_segments,
                remote_generation,
                binary_output,
                vt_query_ownership,
            } => {
                assert_eq!(epoch, 12345);
                assert_eq!(session_id, "term-1");
                assert_eq!(start_sequence, Some(1));
                assert_eq!(end_sequence, Some(10));
                assert!(gap.is_none());
                assert_eq!(history.as_ref(), b"initial prompt $ ");
                assert_eq!(pty_cols, None);
                assert_eq!(pty_rows, None);
                assert_eq!(history_segments, Vec::<HistorySegmentWire>::new());
                assert_eq!(remote_generation, None);
                assert!(
                    !binary_output,
                    "an answer without the field keeps JSON framing"
                );
                assert_eq!(vt_query_ownership, VtQueryOwnership::Client);
            }
            _ => panic!("Expected AttachOk variant"),
        }

        // Segmented history round-trip preserving base64 bytes
        let segmented_attach_resp = DaemonResponse::AttachOk {
            epoch: 12345,
            session_id: "term-1".to_string(),
            start_sequence: Some(1),
            end_sequence: Some(2),
            gap: None,
            history: bytes::Bytes::from(b"AB".to_vec()),
            pty_cols: Some(120),
            pty_rows: Some(30),
            history_segments: vec![
                HistorySegmentWire {
                    cols: Some(80),
                    rows: Some(24),
                    bytes: bytes::Bytes::from(b"A".to_vec()),
                },
                HistorySegmentWire {
                    cols: Some(120),
                    rows: Some(30),
                    bytes: bytes::Bytes::from(b"B".to_vec()),
                },
            ],
            remote_generation: None,
            binary_output: false,
            vt_query_ownership: VtQueryOwnership::Client,
        };
        let seg_resp_json =
            serde_json::to_string(&segmented_attach_resp).expect("serialize segmented attach resp");
        assert!(seg_resp_json.contains(r#""historySegments":[{""#));
        assert!(seg_resp_json.contains(r#""bytes":"QQ==""#));
        assert!(seg_resp_json.contains(r#""bytes":"Qg==""#));
        let seg_deserialized: DaemonResponse =
            serde_json::from_str(&seg_resp_json).expect("deserialize segmented attach resp");
        match seg_deserialized {
            DaemonResponse::AttachOk {
                history_segments, ..
            } => {
                assert_eq!(
                    history_segments,
                    vec![
                        HistorySegmentWire {
                            cols: Some(80),
                            rows: Some(24),
                            bytes: bytes::Bytes::from(b"A".to_vec()),
                        },
                        HistorySegmentWire {
                            cols: Some(120),
                            rows: Some(30),
                            bytes: bytes::Bytes::from(b"B".to_vec()),
                        },
                    ]
                );
            }
            _ => panic!("Expected AttachOk variant"),
        }

        // Serialization and deserialization with ptyCols / ptyRows
        let sized_attach_resp = DaemonResponse::AttachOk {
            epoch: 12345,
            session_id: "term-1".to_string(),
            start_sequence: Some(1),
            end_sequence: Some(10),
            gap: None,
            history: bytes::Bytes::from(b"initial prompt $ ".to_vec()),
            pty_cols: Some(120),
            pty_rows: Some(30),
            history_segments: Vec::new(),
            remote_generation: None,
            binary_output: false,
            vt_query_ownership: VtQueryOwnership::Client,
        };
        let sized_resp_json =
            serde_json::to_string(&sized_attach_resp).expect("serialize sized attach resp");
        assert!(sized_resp_json.contains(r#""ptyCols":120"#));
        assert!(sized_resp_json.contains(r#""ptyRows":30"#));
        let sized_deserialized: DaemonResponse =
            serde_json::from_str(&sized_resp_json).expect("deserialize sized attach resp");
        match sized_deserialized {
            DaemonResponse::AttachOk {
                pty_cols, pty_rows, ..
            } => {
                assert_eq!(pty_cols, Some(120));
                assert_eq!(pty_rows, Some(30));
            }
            _ => panic!("Expected AttachOk variant"),
        }
    }

    #[test]
    fn test_describe_session_and_spawn_v2_serde() {
        let spawn_req = DaemonRequest::Spawn {
            client_request_id: "req-abc-123".to_string(),
            workspace_id: "default".to_string(),
            worktree: None,
            cwd: Some("/tmp/test-cwd".to_string()),
            cols: 120,
            rows: 40,
            shell: None,
            startup: None,
            local_split: None,
            session_id: None,
        };
        let spawn_json = serde_json::to_string(&spawn_req).expect("serialize spawn");
        assert!(spawn_json.contains(r#""clientRequestId":"req-abc-123""#));
        assert!(spawn_json.contains(r#""cwd":"/tmp/test-cwd""#));

        let describe_req = DaemonRequest::DescribeSession {
            session_id: "session-99".to_string(),
        };
        let desc_json = serde_json::to_string(&describe_req).expect("serialize describe");
        assert!(desc_json.contains(r#""sessionId":"session-99""#));

        let desc_resp = DaemonResponse::DescribeSessionOk {
            daemon_epoch: None,
            session: DaemonSessionDetails {
                session_id: "session-99".to_string(),
                workspace_id: Some("default".to_string()),
                worktree: None,
                cwd: Some("/tmp/test-cwd".to_string()),
                cols: 120,
                rows: 40,
                running: true,
                start_sequence: Some(5),
                end_sequence: Some(50),
                last_output_age_ms: None,
                suspended: false,
                reader_paused: None,
                kernel_stopped: None,
                registry_suspended: None,
                suspension_source: None,
                incarnation: None,
                recovery_authority: None,
                is_paired_proxy: None,
                generation: None,
                stream_attachments: None,
            },
        };
        let desc_resp_json = serde_json::to_string(&desc_resp).expect("serialize describe resp");
        assert!(desc_resp_json.contains(r#""running":true"#));
        assert!(desc_resp_json.contains(r#""startSequence":5"#));
    }

    #[test]
    fn describe_details_decode_without_last_output_age_ms() {
        // Older daemons (pre-last-output field) must still deserialize: the
        // auto-suspend ground-truth guard treats a missing field as unknown.
        let decoded: DaemonResponse = serde_json::from_str(
            r#"{"type":"describeSessionOk","session":{"sessionId":"s","cols":80,"rows":24,"running":true}}"#,
        )
        .expect("legacy describe response must decode");
        match decoded {
            DaemonResponse::DescribeSessionOk {
                session,
                daemon_epoch,
            } => {
                assert_eq!(daemon_epoch, None);
                assert_eq!(session.last_output_age_ms, None);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn test_handshake_token_wire_shape_and_backward_compatibility() {
        // The server reads the token from the raw first line, so it has to be a top-level
        // `token` field beside `version` for a token-enforcing transport to authenticate.
        let with_token = DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: Some("abc".to_string()),
        };
        let with_token_json = serde_json::to_string(&with_token).expect("serialize handshake");
        assert!(with_token_json.contains(r#""token":"abc""#));

        // Back-compat: unix connections carry no token, and an absent token must not put a
        // `token` key on the wire at all.
        let without_token = DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        };
        let without_token_json =
            serde_json::to_string(&without_token).expect("serialize handshake");
        assert!(!without_token_json.contains("token"));

        // Back-compat: a frame written before the field existed still decodes.
        let legacy: DaemonRequest = serde_json::from_str(r#"{"type":"handshake","version":5}"#)
            .expect("deserialize legacy handshake");
        match legacy {
            DaemonRequest::Handshake { version, token } => {
                // A legacy frame decodes with its own version; negotiation rejects it later.
                assert_eq!(version, 5);
                assert_eq!(token, None);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn handshake_and_list_sessions_preserve_version_and_epoch() {
        assert_eq!(
            DAEMON_PROTOCOL_VERSION,
            if cfg!(feature = "qa-protocol-bump") {
                7
            } else {
                6
            }
        );

        let hs = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: 9999,
            epoch: 777777,
            binary_path: Some("/bin/ferryx".to_string()),
            binary_mtime_ms: Some(1700000000000),
            daemon_version: Some("2026.902.2".to_string()),
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        let hs_json = serde_json::to_string(&hs).expect("serialize handshake");
        assert!(hs_json.contains(r#""epoch":777777"#));
        let wire: serde_json::Value = serde_json::from_str(&hs_json).expect("handshake JSON");
        assert_eq!(wire["version"], DAEMON_PROTOCOL_VERSION);
        assert!(hs_json.contains(r#""binaryPath":"/bin/ferryx""#));
        assert!(hs_json.contains(r#""binaryMtimeMs":1700000000000"#));
        assert!(hs_json.contains(r#""daemonVersion":"2026.902.2""#));

        // Back-compat: JSON without binary/version fields deserializes with None
        let legacy_hs_json = r#"{"type":"handshakeOk","version":3,"pid":9999,"epoch":777777}"#;
        let legacy_hs: DaemonResponse =
            serde_json::from_str(legacy_hs_json).expect("deserialize legacy handshake");
        match legacy_hs {
            DaemonResponse::HandshakeOk {
                binary_path,
                binary_mtime_ms,
                daemon_version,
                ..
            } => {
                assert_eq!(binary_path, None);
                assert_eq!(binary_mtime_ms, None);
                assert_eq!(daemon_version, None);
            }
            _ => panic!("Expected HandshakeOk"),
        }

        let list = DaemonResponse::ListSessionsOk {
            epoch: 777777,
            sessions: vec!["s1".to_string(), "s2".to_string()],
        };
        let list_json = serde_json::to_string(&list).expect("serialize list");
        assert!(list_json.contains(r#""epoch":777777"#));
    }

    #[test]
    fn test_spawn_shell_field_roundtrip_and_backward_compatibility() {
        // Back-compat: JSON without shell field deserializes to None
        let legacy_json = r#"{"type":"spawn","clientRequestId":"req-1","workspaceId":"ws-1","worktree":null,"cwd":"/home","cols":80,"rows":24}"#;
        let req: DaemonRequest =
            serde_json::from_str(legacy_json).expect("deserialize legacy spawn");
        match req {
            DaemonRequest::Spawn {
                client_request_id,
                workspace_id,
                worktree,
                cwd,
                cols,
                rows,
                shell,
                startup,
                local_split,
                session_id,
            } => {
                assert_eq!(session_id, None);
                assert_eq!(client_request_id, "req-1");
                assert_eq!(workspace_id, "ws-1");
                assert_eq!(worktree, None);
                assert_eq!(cwd, Some("/home".to_string()));
                assert_eq!(cols, 80);
                assert_eq!(rows, 24);
                assert_eq!(shell, None);
                assert_eq!(startup, None);
                // Legacy wire JSON predates the local-split envelope; it must decode as absent.
                assert_eq!(local_split, None);
            }
            _ => panic!("Expected Spawn variant"),
        }

        // Back-compat: JSON with explicit "startup": null deserializes to None
        let null_startup_json = r#"{"type":"spawn","clientRequestId":"req-null","workspaceId":"ws-1","worktree":null,"cwd":"/home","cols":80,"rows":24,"startup":null}"#;
        let req_null: DaemonRequest =
            serde_json::from_str(null_startup_json).expect("deserialize null startup spawn");
        match req_null {
            DaemonRequest::Spawn { startup, .. } => {
                assert_eq!(startup, None);
            }
            _ => panic!("Expected Spawn variant"),
        }

        // Roundtrip with shell: "pwsh"
        let spawn_with_shell = DaemonRequest::Spawn {
            client_request_id: "req-2".to_string(),
            workspace_id: "ws-2".to_string(),
            worktree: None,
            cwd: None,
            cols: 100,
            rows: 30,
            shell: Some("pwsh".to_string()),
            startup: None,
            local_split: None,
            session_id: None,
        };
        let serialized =
            serde_json::to_string(&spawn_with_shell).expect("serialize spawn with shell");
        assert!(serialized.contains(r#""shell":"pwsh""#));
        let deserialized: DaemonRequest =
            serde_json::from_str(&serialized).expect("deserialize spawn with shell");
        match deserialized {
            DaemonRequest::Spawn { shell, startup, .. } => {
                assert_eq!(shell, Some("pwsh".to_string()));
                assert_eq!(startup, None);
            }
            _ => panic!("Expected Spawn variant"),
        }

        #[cfg(not(feature = "qa-protocol-bump"))]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 6);
        #[cfg(feature = "qa-protocol-bump")]
        assert_eq!(DAEMON_PROTOCOL_VERSION, 7);
    }

    #[test]
    fn test_spawn_with_agent_resume_startup_roundtrip() {
        // Given: a typed daemon spawn request with structured agent resume startup
        let req_json = r#"{
            "type": "spawn",
            "clientRequestId": "req-resume-1",
            "workspaceId": "ws-1",
            "worktree": null,
            "cwd": "/path/to/repo",
            "cols": 80,
            "rows": 24,
            "startup": {
                "kind": "agentResume",
                "agentType": "claude",
                "providerSession": {
                    "key": "session_id",
                    "id": "claude-session-123",
                    "transcriptPath": "/path/to/transcript.json"
                }
            }
        }"#;

        // When: deserialized into DaemonRequest
        let deserialized: DaemonRequest =
            serde_json::from_str(req_json).expect("deserialize spawn with agent resume startup");

        // Then: startup field contains structured agent resume payload
        match deserialized {
            DaemonRequest::Spawn { startup, .. } => {
                let startup = startup.expect("startup must be present");
                assert_eq!(
                    startup,
                    TerminalStartup::AgentResume {
                        agent_type: "claude".to_string(),
                        provider_session: AgentProviderSession {
                            launcher: None,
                            key: AgentProviderSessionKey::SessionId,
                            id: "claude-session-123".to_string(),
                            transcript_path: Some("/path/to/transcript.json".to_string()),
                        },
                    }
                );
            }
            _ => panic!("Expected DaemonRequest::Spawn variant"),
        }
    }

    #[test]
    fn test_upgrade_binary_protocol_serde_roundtrip() {
        let launch = TerminalStartup::AgentLaunch {
            command: "claude".to_string(),
            args: vec!["--model".to_string(), "opus".to_string()],
            account_id: None,
        };
        let json = serde_json::to_value(&launch).expect("serialize agent launch");
        assert_eq!(
            json,
            serde_json::json!({"kind": "agentLaunch", "command": "claude", "args": ["--model", "opus"]})
        );
        assert_eq!(
            serde_json::from_value::<TerminalStartup>(json).expect("deserialize agent launch"),
            launch
        );

        let req = DaemonRequest::UpgradeBinary {
            new_binary_path: None,
        };
        let json = serde_json::to_string(&req).expect("serialize UpgradeBinary");
        assert_eq!(json, r#"{"type":"upgradeBinary"}"#);
        let deserialized: DaemonRequest =
            serde_json::from_str(&json).expect("deserialize UpgradeBinary");
        assert!(matches!(
            deserialized,
            DaemonRequest::UpgradeBinary {
                new_binary_path: None
            }
        ));

        let req_with_path = DaemonRequest::UpgradeBinary {
            new_binary_path: Some("/Applications/Ferryx.app/Contents/MacOS/ferryx".to_string()),
        };
        let json_with_path =
            serde_json::to_string(&req_with_path).expect("serialize UpgradeBinary with path");
        assert!(json_with_path
            .contains(r#""newBinaryPath":"/Applications/Ferryx.app/Contents/MacOS/ferryx""#));
        let deserialized_with_path: DaemonRequest =
            serde_json::from_str(&json_with_path).expect("deserialize UpgradeBinary with path");
        match deserialized_with_path {
            DaemonRequest::UpgradeBinary { new_binary_path } => {
                assert_eq!(
                    new_binary_path,
                    Some("/Applications/Ferryx.app/Contents/MacOS/ferryx".to_string())
                );
            }
            _ => panic!("Expected UpgradeBinary"),
        }

        for (variant, expected_type) in [
            (DaemonResponse::UpgradeScheduled, "upgradeScheduled"),
            (DaemonResponse::UpgradeNotNeeded, "upgradeNotNeeded"),
            (DaemonResponse::UpgradeDeferred, "upgradeDeferred"),
            (DaemonResponse::UpgradeUnsupported, "upgradeUnsupported"),
        ] {
            let resp_json = serde_json::to_string(&variant).expect("serialize response");
            assert_eq!(resp_json, format!(r#"{{"type":"{expected_type}"}}"#));
            let deserialized_resp: DaemonResponse =
                serde_json::from_str(&resp_json).expect("deserialize response");
            match (&variant, &deserialized_resp) {
                (DaemonResponse::UpgradeScheduled, DaemonResponse::UpgradeScheduled) => {}
                (DaemonResponse::UpgradeNotNeeded, DaemonResponse::UpgradeNotNeeded) => {}
                (DaemonResponse::UpgradeDeferred, DaemonResponse::UpgradeDeferred) => {}
                (DaemonResponse::UpgradeUnsupported, DaemonResponse::UpgradeUnsupported) => {}
                _ => panic!("Mismatch deserializing {expected_type}"),
            }
        }
    }

    #[test]
    fn test_handover_protocol_serde_roundtrip() {
        let prep_req = DaemonRequest::PrepareHandover;
        let prep_json = serde_json::to_string(&prep_req).expect("serialize PrepareHandover");
        assert_eq!(prep_json, r#"{"type":"prepareHandover"}"#);
        let prep_deser: DaemonRequest =
            serde_json::from_str(&prep_json).expect("deserialize PrepareHandover");
        assert!(matches!(prep_deser, DaemonRequest::PrepareHandover));

        let commit_req = DaemonRequest::CommitHandover {
            legacy_socket_path: Some("/tmp/legacy.sock".to_string()),
        };
        let commit_json = serde_json::to_string(&commit_req).expect("serialize CommitHandover");
        assert!(commit_json.contains(r#""legacySocketPath":"/tmp/legacy.sock""#));
        let commit_deser: DaemonRequest =
            serde_json::from_str(&commit_json).expect("deserialize CommitHandover");
        match commit_deser {
            DaemonRequest::CommitHandover { legacy_socket_path } => {
                assert_eq!(legacy_socket_path, Some("/tmp/legacy.sock".to_string()));
            }
            _ => panic!("Expected CommitHandover"),
        }

        let abort_req = DaemonRequest::AbortHandover;
        let abort_json = serde_json::to_string(&abort_req).expect("serialize AbortHandover");
        assert_eq!(abort_json, r#"{"type":"abortHandover"}"#);

        let prep_resp = DaemonResponse::PrepareHandoverOk {
            legacy_socket_path: "/tmp/legacy.sock".to_string(),
            active_sessions: vec!["s1".to_string(), "s2".to_string()],
        };
        let prep_resp_json =
            serde_json::to_string(&prep_resp).expect("serialize PrepareHandoverOk");
        assert!(prep_resp_json.contains(r#""legacySocketPath":"/tmp/legacy.sock""#));
        assert!(prep_resp_json.contains(r#""activeSessions":["s1","s2"]"#));

        let commit_resp = DaemonResponse::CommitHandoverOk;
        let commit_resp_json =
            serde_json::to_string(&commit_resp).expect("serialize CommitHandoverOk");
        assert_eq!(commit_resp_json, r#"{"type":"commitHandoverOk"}"#);

        let abort_resp = DaemonResponse::AbortHandoverOk;
        let abort_resp_json =
            serde_json::to_string(&abort_resp).expect("serialize AbortHandoverOk");
        assert_eq!(abort_resp_json, r#"{"type":"abortHandoverOk"}"#);

        let rej_resp = DaemonResponse::HandoverRejected {
            reason: "Already in progress".to_string(),
        };
        let rej_json = serde_json::to_string(&rej_resp).expect("serialize HandoverRejected");
        assert!(rej_json.contains(r#""reason":"Already in progress""#));
    }

    #[test]
    fn test_dag_streaming_protocol_serde() {
        let sub_req = DaemonRequest::SubscribeDag {
            workspace_id: "ws-dag".to_string(),
            project_path: "/remote/path".to_string(),
            paired: None,
        };
        let sub_json = serde_json::to_string(&sub_req).expect("serialize SubscribeDag");
        assert!(sub_json.contains(r#""type":"subscribeDag""#));
        assert!(sub_json.contains(r#""workspaceId":"ws-dag""#));
        assert!(sub_json.contains(r#""projectPath":"/remote/path""#));
        let sub_deser: DaemonRequest =
            serde_json::from_str(&sub_json).expect("deserialize SubscribeDag");
        match sub_deser {
            DaemonRequest::SubscribeDag {
                workspace_id,
                project_path,
                paired,
            } => {
                assert_eq!(workspace_id, "ws-dag");
                assert_eq!(project_path, "/remote/path");
                assert!(paired.is_none());
            }
            _ => panic!("Expected SubscribeDag"),
        }

        // A paired subscription carries the authenticated host identity end to end.
        let paired_req = DaemonRequest::SubscribeDag {
            workspace_id: "daemon:abc".to_string(),
            project_path: "paired".to_string(),
            paired: Some(PairedDagBinding {
                host_id: "https://relay.example/host/m1".to_string(),
                generation: crate::scoped_contracts::Epoch(7),
                remote_workspace_id: "project-remote".to_string(),
            }),
        };
        let paired_json =
            serde_json::to_string(&paired_req).expect("serialize paired SubscribeDag");
        assert!(paired_json.contains(r#""remoteWorkspaceId":"project-remote""#));
        match serde_json::from_str::<DaemonRequest>(&paired_json).expect("deserialize paired") {
            DaemonRequest::SubscribeDag {
                paired: Some(binding),
                ..
            } => {
                assert_eq!(binding.host_id, "https://relay.example/host/m1");
                assert_eq!(binding.generation.0, 7);
                assert_eq!(binding.remote_workspace_id, "project-remote");
            }
            _ => panic!("Expected paired SubscribeDag"),
        }

        let unsub_req = DaemonRequest::UnsubscribeDag {
            workspace_id: "ws-dag".to_string(),
            project_path: "/remote/path".to_string(),
        };
        let unsub_json = serde_json::to_string(&unsub_req).expect("serialize UnsubscribeDag");
        assert!(unsub_json.contains(r#""type":"unsubscribeDag""#));
        let unsub_deser: DaemonRequest =
            serde_json::from_str(&unsub_json).expect("deserialize UnsubscribeDag");
        match unsub_deser {
            DaemonRequest::UnsubscribeDag {
                workspace_id,
                project_path,
            } => {
                assert_eq!(workspace_id, "ws-dag");
                assert_eq!(project_path, "/remote/path");
            }
            _ => panic!("Expected UnsubscribeDag"),
        }

        let sub_ok = DaemonResponse::SubscribeDagOk;
        let sub_ok_json = serde_json::to_string(&sub_ok).expect("serialize SubscribeDagOk");
        assert_eq!(sub_ok_json, r#"{"type":"subscribeDagOk"}"#);

        let unsub_ok = DaemonResponse::UnsubscribeDagOk;
        let unsub_ok_json = serde_json::to_string(&unsub_ok).expect("serialize UnsubscribeDagOk");
        assert_eq!(unsub_ok_json, r#"{"type":"unsubscribeDagOk"}"#);

        let set: DaemonRequest = serde_json::from_str(
            r#"{"type":"remoteDesktopHostSet","enabled":true,"allowInput":false,"allowClipboard":true}"#,
        )
        .expect("parse RemoteDesktopHostSet");
        assert!(matches!(
            set,
            DaemonRequest::RemoteDesktopHostSet {
                enabled: true,
                allow_input: false,
                allow_clipboard: true
            }
        ));
        let respond: DaemonRequest = serde_json::from_str(
            r#"{"type":"remoteDesktopHostRespond","requestId":"r-1","approve":false}"#,
        )
        .expect("parse RemoteDesktopHostRespond");
        assert!(matches!(
            respond,
            DaemonRequest::RemoteDesktopHostRespond { ref request_id, approve: false } if request_id == "r-1"
        ));
        assert_eq!(
            serde_json::to_string(&DaemonRequest::RemoteDesktopHostGet).expect("serialize"),
            r#"{"type":"remoteDesktopHostGet"}"#
        );
        let rd_state = DaemonResponse::RemoteDesktopHostState {
            state: RdHostState {
                enabled: true,
                running: false,
                allow_input: true,
                allow_clipboard: false,
                sessions: Vec::new(),
                pending: vec![RdHostPending {
                    request_id: "r-1".into(),
                    client_name: "Laptop".into(),
                }],
                error: Some("capture denied".into()),
            },
        };
        let rd_json: serde_json::Value =
            serde_json::to_value(&rd_state).expect("serialize RD state");
        assert_eq!(rd_json["type"], "remoteDesktopHostState");
        assert_eq!(rd_json["state"]["allowClipboard"], false);
        assert_eq!(rd_json["state"]["pending"][0]["clientName"], "Laptop");

        let snapshot = crate::dag::journal::DagRunSnapshot {
            run_id: "run-123".to_string(),
            run_key: "key-1".to_string(),
            name: "test-run".to_string(),
            status: crate::dag::journal::DagRunStatus::Running,
            started_at: Some("2026-09-19T00:00:00Z".to_string()),
            completed_at: None,
            updated_at: None,
            amend_count: 0,
            amend_history: None,
            diagnostics: None,
            parent_session_id: None,
            root_session_id: None,
            nodes: vec![],
            edges: vec![],
            waves: vec![],
            critical_path: vec![],
            bottlenecks: vec![],
            counts: crate::dag::journal::DagRunCounts::default(),
        };

        let updated_msg = DaemonStreamMessage::DagRunUpdated {
            workspace_id: std::borrow::Cow::Borrowed("ws-dag"),
            project_path: std::borrow::Cow::Borrowed("/remote/path"),
            snapshot: Box::new(snapshot.clone()),
        };
        let updated_json = serde_json::to_string(&updated_msg).expect("serialize DagRunUpdated");
        assert!(updated_json.contains(r#""type":"dagRunUpdated""#));
        assert!(updated_json.contains(r#""workspaceId":"ws-dag""#));
        assert!(updated_json.contains(r#""projectPath":"/remote/path""#));
        assert!(updated_json.contains(r#""runId":"run-123""#));

        let updated_deser: DaemonStreamMessage =
            serde_json::from_str(&updated_json).expect("deserialize DagRunUpdated");
        assert_eq!(updated_deser, updated_msg);

        let inv_msg = DaemonStreamMessage::DagInventory {
            workspace_id: std::borrow::Cow::Borrowed("ws-dag"),
            project_path: std::borrow::Cow::Borrowed("/remote/path"),
            runs: vec![snapshot],
        };
        let inv_json = serde_json::to_string(&inv_msg).expect("serialize DagInventory");
        assert!(inv_json.contains(r#""type":"dagInventory""#));
        assert!(inv_json.contains(r#""workspaceId":"ws-dag""#));
        assert!(inv_json.contains(r#""projectPath":"/remote/path""#));

        let inv_deser: DaemonStreamMessage =
            serde_json::from_str(&inv_json).expect("deserialize DagInventory");
        assert_eq!(inv_deser, inv_msg);
    }

    #[test]
    fn vault_requests_and_responses_round_trip_on_the_daemon_wire() {
        let status = serde_json::json!({"type":"vaultStatusV1"});
        let request: DaemonRequest = serde_json::from_value(status.clone()).unwrap();
        assert!(matches!(request, DaemonRequest::VaultStatusV1));
        assert_eq!(serde_json::to_value(&request).unwrap(), status);
        assert!(!request.is_owner_supervisor_control());

        // The owner operation is opaque to the daemon protocol: an older peer that does not
        // know the method still round-trips the envelope unchanged.
        let owner = serde_json::json!({
            "type":"vaultOwnerV1",
            "op":{"method":"audit.verify","params":{}}
        });
        let request: DaemonRequest = serde_json::from_value(owner.clone()).unwrap();
        assert!(matches!(request, DaemonRequest::VaultOwnerV1 { .. }));
        assert_eq!(serde_json::to_value(&request).unwrap(), owner);
        assert!(request.is_owner_supervisor_control());

        let status_ok = DaemonResponse::VaultStatusV1Ok {
            status: crate::vault::VaultBrokerStatus {
                ready: true,
                code: None,
                writer_epoch: 4,
                remote_stop_reason: None,
            },
        };
        let text = serde_json::to_string(&status_ok).unwrap();
        assert!(text.contains(r#""type":"vaultStatusV1Ok""#), "{text}");
        assert!(text.contains(r#""status":{"#), "{text}");
        assert!(text.contains(r#""writerEpoch":4"#), "{text}");
        let decoded: DaemonResponse = serde_json::from_str(&text).unwrap();
        assert!(matches!(
            decoded,
            DaemonResponse::VaultStatusV1Ok { status } if status.ready && status.writer_epoch == 4
        ));

        let owner_ok = DaemonResponse::VaultOwnerV1Ok {
            result: serde_json::json!({"entries": 3, "files": 1}),
        };
        let text = serde_json::to_string(&owner_ok).unwrap();
        assert!(text.contains(r#""type":"vaultOwnerV1Ok""#), "{text}");
        assert!(text.contains(r#""result":{"#), "{text}");
        assert!(text.contains(r#""entries":3"#), "{text}");
        let decoded: DaemonResponse = serde_json::from_str(&text).unwrap();
        assert!(matches!(
            decoded,
            DaemonResponse::VaultOwnerV1Ok { result } if result["entries"] == 3
        ));
    }

    #[test]
    fn agent_control_request_enforces_one_supervisor_id_wire_rule() {
        let base = serde_json::json!({
            "type": "agentControl",
            "request": {
                "op": "stop",
                "sessionId": "s-1",
                "requestId": "r-1"
            }
        });
        let absent: DaemonRequest = serde_json::from_value(base.clone()).unwrap();
        assert!(matches!(
            absent,
            DaemonRequest::AgentControl {
                supervisor_id: None,
                ..
            }
        ));

        let mut with_work = base.clone();
        with_work["supervisorId"] = serde_json::json!("work");
        let work: DaemonRequest = serde_json::from_value(with_work).unwrap();
        assert!(matches!(
            work,
            DaemonRequest::AgentControl {
                supervisor_id: Some(ref id),
                ..
            } if id == "work"
        ));

        let overlong = "a".repeat(33);
        for bad in [
            serde_json::json!(null),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("Work"),
            serde_json::json!("../x"),
            serde_json::json!("1abc"),
            serde_json::json!(overlong),
        ] {
            let mut payload = base.clone();
            payload["supervisorId"] = bad.clone();
            assert!(
                serde_json::from_value::<DaemonRequest>(payload).is_err(),
                "DaemonRequest::AgentControl must refuse supervisorId {bad}"
            );
        }
    }
}

#[cfg(test)]
mod owner_pane_bot_scope_tests {
    use super::*;
    use crate::agent_control::AgentControlOp;

    #[test]
    fn an_owner_pane_operation_belongs_to_its_bot_and_a_forward_keeps_the_fence_out() {
        let request = |fence: Option<u64>| DaemonRequest::AgentControl {
            request: AgentControlOp::List,
            host_id: Some("h".into()),
            supervisor_fence: fence,
            supervisor_account: fence.map(|_| "a".into()),
            supervisor_id: Some("work".into()),
        };
        assert_eq!(request(None).supervisor_bot_scope(), Some(Some("work")));
        assert_eq!(request(Some(1)).supervisor_bot_scope(), None);
    }
}
