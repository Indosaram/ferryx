//! Agent-neutral control surface over every live PTY session the daemon owns.
//!
//! One contract serves every agent: list / read / send / answer / stop. Each session reports
//! where its state came from (`stateSource`) and how faithful the control is (`tier`), so a
//! supervisor can apply policy without knowing which agent runs in the pane. The daemon side
//! lives in `remote::server::agent_control_service` because it reuses the reference-chat screen,
//! prompt and ordered-input transactions; this module owns the wire types, the pure status
//! derivation, and the connect-only `ferryx-cli agents` client.
//!
//! Exit codes match the omon-gateway session-control contract: 0 ok, 2 invalid request,
//! 3 not found / not running / no daemon, 4 refused, 5 other or unknown outcome.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::remote::reference_chat::types::ReferencePromptAnswer;

pub mod delivery;
pub mod events;
pub mod fence;
pub mod inbox;
pub mod model_readback;
pub mod outcome;
pub mod parent_watch;
pub mod pending_input;
pub mod policy;
pub mod secret_seal;
pub mod send_queue;

#[cfg(test)]
mod inbox_tests;
#[cfg(test)]
mod status_projection_invariants_tests;

/// Capability string the daemon advertises in `GetCapabilities` for local agent control.
pub const AGENT_CONTROL_CAPABILITY: &str = "agentControlV1";

/// Capability for relay routes, `wait`/`events`, and control of another host.
///
/// A peer that only advertises [`AGENT_CONTROL_CAPABILITY`] keeps the original local
/// list/read/send/answer/stop contract. Nothing here bumps the daemon protocol version.
pub const AGENT_CONTROL_REMOTE_CAPABILITY: &str = "agentControlRemoteV1";
pub const AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY: &str = "agentControlEpochCursorV1";

/// Capability for [`AgentControlOp::Deliver`]: a send whose reply carries this machine's own
/// causal start receipt. A paired host without it is never sent a supervisor dispatch.
pub const AGENT_CONTROL_RECEIPTS_CAPABILITY: &str = "agentControlReceiptsV1";

/// Capability for [`AgentControlOp::Acknowledge`]: the daemon owns one read state per session.
/// A peer without it is refused `UNSUPPORTED` and never sent the op.
pub const AGENT_CONTROL_ACK_CAPABILITY: &str = "agentControlAckV1";
pub const AGENT_CONTROL_EPISODE_ACK_CAPABILITY: &str = "agentControlEpisodeAckV1";

/// Capability for [`AgentControlOp::Spawn`]: open a new agent pane, optionally as the child of
/// another pane. A peer without it is never sent a spawn.
pub const AGENT_CONTROL_SPAWN_CAPABILITY: &str = "agentControlSpawnV1";

/// A spawned pane may be at most this many levels below a pane nobody spawned.
pub const SPAWN_MAX_DEPTH: u32 = 2;

/// A pane may have at most this many live spawned children at once.
pub const SPAWN_MAX_CHILDREN: usize = 8;

/// The error code of a spawn refused by the depth or child limit.
pub const SPAWN_LIMIT_CODE: &str = "SPAWN_LIMIT";

/// The error code of a spawn whose agent command is not installed on the host.
pub const AGENT_NOT_INSTALLED_CODE: &str = "AGENT_NOT_INSTALLED";

/// Where a spawned pane came from: its parent pane and how deep below an unspawned pane it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lineage {
    pub parent: String,
    pub depth: u32,
    /// The name the spawner gave the child, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The depth a new child of a pane with `parent` lineage gets, or why it is refused.
///
/// A pane nobody spawned is depth 0, so its child is depth 1. A child deeper than
/// [`SPAWN_MAX_DEPTH`], or a parent that already has [`SPAWN_MAX_CHILDREN`] live children,
/// is refused.
pub fn spawn_child_depth(parent: Option<&Lineage>, live_children: usize) -> Result<u32, String> {
    let depth = parent.map_or(0, |lineage| lineage.depth).saturating_add(1);
    if depth > SPAWN_MAX_DEPTH {
        return Err(format!(
            "a spawned pane may be at most {SPAWN_MAX_DEPTH} levels deep"
        ));
    }
    if live_children >= SPAWN_MAX_CHILDREN {
        return Err(format!(
            "a pane may have at most {SPAWN_MAX_CHILDREN} live spawned children"
        ));
    }
    Ok(depth)
}

pub const EXIT_OK: i32 = 0;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;
pub const EXIT_OTHER: i32 = 5;

/// One control operation, carried inside `DaemonRequest::AgentControl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AgentControlOp {
    List,
    Read {
        session_id: String,
    },
    Send {
        session_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Answer {
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        answer: ReferencePromptAnswer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Stop {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Send once, then report from this machine's observer whether the pane started a turn
    /// that only this request can have caused (`agent_control::delivery::deliver`). The reply
    /// is `{delivery}`; a refusal or an unknown outcome is an error exactly as for `Send`.
    /// `observe_ms` bounds the wait for the start (0 is the default deadline).
    Deliver {
        session_id: String,
        text: String,
        request_id: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        observe_ms: u64,
    },
    /// Block until the observer publishes a matching reading, or the log reports a gap.
    ///
    /// `timeout_ms` is clamped to five minutes by the handler. `after` is the event sequence
    /// already seen. `after_revision` skips a reading whose screen revision the caller already has.
    Wait {
        session_id: String,
        until: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_revision: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        after: u64,
        timeout_ms: u64,
    },
    /// Replay observer readings after `after`. A cursor that fell out of the log is a gap.
    Events {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        after: u64,
    },
    /// Mark the session's current attention episode read for every client. Never answers or
    /// resolves an open prompt; a new prompt id or a new completion is unread again.
    Acknowledge {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_episode: Option<String>,
    },
    /// Open a new agent pane in `cwd`. With `parent_session_id` the pane is that pane's child:
    /// it inherits the parent's workspace and worktree and records its lineage. `command` and
    /// `args` are the caller's resolved launch; without them the agent's registry command runs
    /// with no args. `prompt` is delivered once the new pane first reads idle. Never creates a
    /// worktree. The reply is `{session:{sessionId,parentSessionId,depth,...}}`.
    Spawn {
        agent: String,
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        request_id: String,
    },
    /// An agent's question to the person, recorded in the inbox. Allowed while the machine's
    /// agent-control switch is off: it types nothing into any pane.
    Ask(AskPayload),
    /// The person's answer to one inbox ask; a detached or non-blocking ask is mailed to its
    /// pane once, on the pane's next idle edge.
    InboxAnswer(InboxAnswerPayload),
    InboxCancel(InboxCancelPayload),
    /// Done / snooze / undo for the session's current attention episode.
    Triage(TriagePayload),
    /// A send that waits for its moment (`agent_control::send_queue`). Types into the pane.
    ScheduledSend(ScheduledSendPayload),
    /// Resolves a send held with an unknown outcome and drops the unknown human draft.
    ClearUnknownDraft(ClearUnknownDraftPayload),
    /// Reads the machine's resource pressure for lane placement. Changes nothing; a paired host
    /// answers it from `GET /api/v1/resources`.
    HostResources(HostResourcesPayload),
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl AgentControlOp {
    /// Send, Answer and Stop type into the pane. They are never retried with a new request id.
    pub fn is_input_mutation(&self) -> bool {
        match self {
            Self::Send { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Deliver { .. }
            | Self::Spawn { .. } => true,
            Self::List
            | Self::Read { .. }
            | Self::Wait { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. } => false,
            Self::HostResources(_) => false,
            Self::Ask(_)
            | Self::InboxAnswer(_)
            | Self::InboxCancel(_)
            | Self::Triage(_)
            | Self::ScheduledSend(_)
            | Self::ClearUnknownDraft(_) => self
                .team_machine_op()
                .is_some_and(TeamMachineOp::is_input_mutation),
        }
    }

    /// Whether an accepted op changed a pane or stored state; the rest only read.
    pub fn mutates(&self) -> bool {
        self.is_input_mutation()
            || matches!(self, Self::Acknowledge { .. })
            || self
                .team_machine_op()
                .is_some_and(TeamMachineOp::is_state_mutation)
    }

    pub fn mutation_request_id(&self) -> Option<String> {
        let id = match self {
            Self::Send { request_id, .. }
            | Self::Answer { request_id, .. }
            | Self::Stop { request_id, .. } => request_id.clone(),
            Self::Deliver { request_id, .. } | Self::Spawn { request_id, .. } => {
                Some(request_id.clone())
            }
            Self::Ask(AskPayload { request_id, .. })
            | Self::InboxAnswer(InboxAnswerPayload { request_id, .. })
            | Self::InboxCancel(InboxCancelPayload { request_id, .. })
            | Self::Triage(TriagePayload { request_id, .. })
            | Self::ScheduledSend(ScheduledSendPayload { request_id, .. })
            | Self::ClearUnknownDraft(ClearUnknownDraftPayload { request_id, .. }) => {
                Some(request_id.clone())
            }
            Self::List
            | Self::Read { .. }
            | Self::Wait { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. }
            | Self::HostResources(_) => None,
        };
        id.filter(|id| !id.is_empty())
    }

    /// The team-machine operation this op carries, `None` for the original control surface.
    pub fn team_machine_op(&self) -> Option<TeamMachineOp> {
        match self {
            Self::Ask(_) => Some(TeamMachineOp::Ask),
            Self::InboxAnswer(_) => Some(TeamMachineOp::InboxAnswer),
            Self::InboxCancel(_) => Some(TeamMachineOp::InboxCancel),
            Self::Triage(_) => Some(TeamMachineOp::Triage),
            Self::ScheduledSend(_) => Some(TeamMachineOp::ScheduledSend),
            Self::ClearUnknownDraft(_) => Some(TeamMachineOp::ClearUnknownDraft),
            Self::HostResources(_) => Some(TeamMachineOp::HostResources),
            Self::List
            | Self::Read { .. }
            | Self::Send { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Deliver { .. }
            | Self::Wait { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. }
            | Self::Spawn { .. } => None,
        }
    }

    /// The pane a team-machine op names, when it names one. An inbox answer or cancel names its
    /// ask, never a pane.
    pub fn team_session_id(&self) -> Option<&str> {
        match self {
            Self::Ask(AskPayload { session_id, .. })
            | Self::Triage(TriagePayload { session_id, .. })
            | Self::ScheduledSend(ScheduledSendPayload { session_id, .. })
            | Self::ClearUnknownDraft(ClearUnknownDraftPayload { session_id, .. }) => {
                Some(session_id)
            }
            Self::InboxAnswer(_) | Self::InboxCancel(_) | Self::HostResources(_) => None,
            Self::List
            | Self::Read { .. }
            | Self::Send { .. }
            | Self::Answer { .. }
            | Self::Stop { .. }
            | Self::Deliver { .. }
            | Self::Wait { .. }
            | Self::Events { .. }
            | Self::Acknowledge { .. }
            | Self::Spawn { .. } => None,
        }
    }
}

// Team-machine operation payloads. They are frozen here as standalone tagged structs; the
// `AgentControlOp` variants that carry them land together with their dispatchers.

/// An agent's question to the person, recorded in the inbox until answered or cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskPayload {
    pub request_id: String,
    pub session_id: String,
    pub question: String,
    /// Choices the person may pick from; empty for a free-text answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// `blocking`, `replaceKey` and `secretRequest`, flattened beside the fields above; each is
    /// defaulted and left off the wire when unset.
    #[serde(flatten)]
    pub hold: AskHold,
}

/// How `ferryx ask` wants its ask held, sent beside the [`AskPayload`] fields of one `ask` op.
/// A daemon that predates these fields ignores them and records a plain non-blocking question,
/// which the CLI detects from the reply and refuses instead of waiting forever.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskHold {
    /// Hold the connection until the ask is answered; closing it marks the caller detached.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_request: Option<AskSecretRequest>,
}

/// A request for one named secret, answered only with a `SealedSecretEnvelope` for
/// `ephemeral_pubkey_b64` and bound to `machine_attach_pubkey_b64` (both standard base64).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskSecretRequest {
    pub secret_name: String,
    pub ephemeral_pubkey_b64: String,
    pub machine_attach_pubkey_b64: String,
}

/// The person's answer to one inbox ask. Records the answer; typing it is a separate send.
/// A secret request is answered only with `sealed_payload` and an empty `answer`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxAnswerPayload {
    pub request_id: String,
    pub ask_id: String,
    #[serde(default)]
    pub answer: String,
    /// The picked option, when the ask offered options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_payload: Option<inbox::SealedSecretEnvelope>,
}

impl std::fmt::Debug for InboxAnswerPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboxAnswerPayload")
            .field("request_id", &self.request_id)
            .field("ask_id", &self.ask_id)
            .field("answer", &self.answer)
            .field("option_index", &self.option_index)
            .field(
                "sealed_payload",
                &self.sealed_payload.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Withdraws one inbox ask without answering it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxCancelPayload {
    pub request_id: String,
    pub ask_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Where a session sits in the person's triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TriageState {
    Open,
    Snoozed,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TriagePayload {
    pub request_id: String,
    pub session_id: String,
    pub state: TriageState,
    /// Required by `Snoozed`, ignored otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze_until_ms: Option<u64>,
    /// The attention episode the caller triaged. A different current episode is a
    /// `REQUEST_CONFLICT`: a new episode is never settled by a mark meant for an older one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_episode: Option<String>,
    /// The triage revision the caller saw. `Open` with a revision is an undo of the last mark;
    /// a revision that moved on since is a `REQUEST_CONFLICT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// When a scheduled send types its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SendMode {
    /// Now, interrupting a running turn.
    Interrupt,
    /// Once the running turn ends.
    AfterTurn,
    /// When the host next wakes the session.
    NextWake,
    /// At this wall-clock time, in Unix milliseconds.
    AtMs(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledSendPayload {
    pub request_id: String,
    pub session_id: String,
    pub text: String,
    pub mode: SendMode,
}

/// Drops a draft held because its send ended with an unknown outcome. Types nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearUnknownDraftPayload {
    pub request_id: String,
    pub session_id: String,
    /// The request id of the send whose outcome is unknown.
    pub draft_request_id: String,
}

/// Reads the host's resource pressure. Changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostResourcesPayload {
    pub request_id: String,
}

/// The team-machine operations, one per payload above, with their frozen mutation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamMachineOp {
    Ask,
    InboxAnswer,
    InboxCancel,
    Triage,
    ScheduledSend,
    ClearUnknownDraft,
    HostResources,
}

impl TeamMachineOp {
    pub const ALL: [Self; 7] = [
        Self::Ask,
        Self::InboxAnswer,
        Self::InboxCancel,
        Self::Triage,
        Self::ScheduledSend,
        Self::ClearUnknownDraft,
        Self::HostResources,
    ];

    /// The `op` tag the operation will carry inside `DaemonRequest::AgentControl`.
    pub fn op_name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::InboxAnswer => "inboxAnswer",
            Self::InboxCancel => "inboxCancel",
            Self::Triage => "triage",
            Self::ScheduledSend => "scheduledSend",
            Self::ClearUnknownDraft => "clearUnknownDraft",
            Self::HostResources => "hostResources",
        }
    }

    /// Whether the operation types into a pane, exactly as [`AgentControlOp::is_input_mutation`]:
    /// such an operation is never retried with a new request id. Only a scheduled send types.
    pub fn is_input_mutation(self) -> bool {
        match self {
            Self::ScheduledSend => true,
            Self::Ask
            | Self::InboxAnswer
            | Self::InboxCancel
            | Self::Triage
            | Self::ClearUnknownDraft
            | Self::HostResources => false,
        }
    }

    /// The capability a peer must advertise before this operation is sent to it.
    pub fn capability(self) -> &'static str {
        use crate::daemon::protocol::{
            INBOX_ASK_V1, RESOURCE_PRESSURE_V1, SCHEDULED_SEND_V1, SESSION_TRIAGE_V1,
        };
        match self {
            Self::Ask | Self::InboxAnswer | Self::InboxCancel => INBOX_ASK_V1,
            Self::Triage => SESSION_TRIAGE_V1,
            Self::ScheduledSend | Self::ClearUnknownDraft => SCHEDULED_SEND_V1,
            Self::HostResources => RESOURCE_PRESSURE_V1,
        }
    }

    /// Whether the operation changes stored state without typing into a pane.
    pub fn is_state_mutation(self) -> bool {
        match self {
            Self::Ask
            | Self::InboxAnswer
            | Self::InboxCancel
            | Self::Triage
            | Self::ClearUnknownDraft => true,
            Self::ScheduledSend | Self::HostResources => false,
        }
    }
}

/// The capability a peer must advertise before this operation is sent.
///
/// Local list/read/send/answer/stop stay on `agentControlV1`, anything that crosses a host
/// requires `agentControlRemoteV1`, and the observer stream (`wait`, `events`) requires the
/// epoch cursor wherever it runs.
pub fn required_capability(op: &AgentControlOp, host_id: Option<&str>) -> &'static str {
    if let Some(team) = op.team_machine_op() {
        return team.capability();
    }
    if matches!(op, AgentControlOp::Deliver { .. }) {
        return AGENT_CONTROL_RECEIPTS_CAPABILITY;
    }
    if matches!(op, AgentControlOp::Acknowledge { .. }) {
        return if matches!(
            op,
            AgentControlOp::Acknowledge {
                expected_episode: Some(_),
                ..
            }
        ) {
            AGENT_CONTROL_EPISODE_ACK_CAPABILITY
        } else {
            AGENT_CONTROL_ACK_CAPABILITY
        };
    }
    if matches!(op, AgentControlOp::Spawn { .. }) {
        return AGENT_CONTROL_SPAWN_CAPABILITY;
    }
    if matches!(
        op,
        AgentControlOp::Wait { .. } | AgentControlOp::Events { .. }
    ) {
        return AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY;
    }
    if host_id.is_some() {
        AGENT_CONTROL_REMOTE_CAPABILITY
    } else {
        AGENT_CONTROL_CAPABILITY
    }
}

pub fn capability_advertised(capabilities: &[String], required: &str) -> bool {
    capabilities.iter().any(|name| name == required)
}

/// How faithful control of a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentTier {
    /// The agent reports its own state through the Ferryx extension.
    Native,
    /// Only the reconstructed screen is known.
    Screen,
}

/// The session's activity, in one vocabulary for every agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentControlState {
    Working,
    Blocked,
    Idle,
    Unknown,
}

/// Where the state was read from, so policy can trust a provider report over a screen guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentStateSource {
    Provider,
    Screen,
    None,
}

/// What the agent extension last reported for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderReport {
    pub agent: Option<String>,
    pub state: String,
    /// The frame came from the program itself (its extension or an OSC 7501 report), not from a
    /// daemon release or a manual reset.
    pub self_reported: bool,
    pub detail: Option<String>,
    /// How the reported turn ended, when the report says.
    pub outcome: Option<crate::daemon::protocol::AgentOutcome>,
}

/// The derived status of one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DerivedStatus {
    pub tier: AgentTier,
    pub state: AgentControlState,
    pub source: AgentStateSource,
}

fn provider_state(word: &str) -> Option<AgentControlState> {
    use ferryx_core::protocol_kernels::AgentStateWord;
    Some(match AgentStateWord::parse(word)? {
        AgentStateWord::Working => AgentControlState::Working,
        AgentStateWord::Blocked => AgentControlState::Blocked,
        AgentStateWord::Idle => AgentControlState::Idle,
    })
}

/// Combine the provider report, the screen detection and a detected pending prompt.
///
/// A self-reported provider state wins; a released or reset report says nothing about the agent
/// and falls through to the screen. A prompt the screen holds is always `blocked`: the pane is
/// waiting for an answer whatever the last report said.
pub fn derive_status(
    provider: Option<&ProviderReport>,
    screen: Option<crate::agent_detect::AgentActivity>,
    pending_prompt: bool,
) -> DerivedStatus {
    use crate::agent_detect::AgentActivity;
    let native = provider.filter(|report| report.self_reported);
    if let Some(state) = native.and_then(|report| provider_state(&report.state)) {
        // Unless the provider itself said it is blocked, the prompt on the screen is the source.
        if pending_prompt && state != AgentControlState::Blocked {
            return DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Blocked,
                source: AgentStateSource::Screen,
            };
        }
        return DerivedStatus {
            tier: AgentTier::Native,
            state,
            source: AgentStateSource::Provider,
        };
    }
    let tier = if native.is_some() {
        AgentTier::Native
    } else {
        AgentTier::Screen
    };
    if pending_prompt {
        return DerivedStatus {
            tier,
            state: AgentControlState::Blocked,
            source: AgentStateSource::Screen,
        };
    }
    match screen {
        Some(activity) => DerivedStatus {
            tier,
            state: match activity {
                AgentActivity::Working => AgentControlState::Working,
                AgentActivity::Blocked => AgentControlState::Blocked,
                AgentActivity::Idle => AgentControlState::Idle,
            },
            source: AgentStateSource::Screen,
        },
        None => DerivedStatus {
            tier,
            state: AgentControlState::Unknown,
            source: AgentStateSource::None,
        },
    }
}

/// The exit code a daemon error code maps to.
pub fn exit_code_for(code: &str) -> i32 {
    match code {
        "INVALID_REQUEST" | "PAYLOAD_TOO_LARGE" => EXIT_INVALID,
        "NOT_FOUND" | "TARGET_EXPIRED" => EXIT_NOT_FOUND,
        "UNAUTHORIZED"
        | "FORBIDDEN"
        | "CONTROL_CONFLICT"
        | "REQUEST_CONFLICT"
        | "PROVIDER_OWNED"
        | "UNSUPPORTED"
        | "CAPTURE_UNSUPPORTED"
        | "SPAWN_LIMIT"
        | "AGENT_NOT_INSTALLED"
        | "DAEMON_DRAINING"
        | "DAEMON_RETIRING"
        | "HANDOVER_BUSY"
        | crate::cli::host_ref::AMBIGUOUS_HOST => EXIT_REFUSED,
        _ => EXIT_OTHER,
    }
}

pub const AGENTS_USAGE: &str = "usage: ferryx-cli agents list [--host <id>] [--json]\n       ferryx-cli agents read <session> [--host <id>] [--json]\n       ferryx-cli agents send <session> <text> [--request-id <id>] [--host <id>] [--json]\n       ferryx-cli agents answer <session> --prompt <id> --revision <rev> (--option <n> | --options <n,m> | --text <t>) [--request-id <id>] [--host <id>] [--json]\n       ferryx-cli agents stop <session> [--request-id <id>] [--host <id>] [--json]\n       ferryx-cli agents wait <session> --until <working|blocked|idle|prompt|any> [--instance <id>] [--after <seq>] [--revision <rev>] [--timeout-ms <ms>] [--host <id>] [--json]\n       ferryx-cli agents events [--instance <id>] [--after <seq>] [--host <id>] [--json]\n       ferryx-cli agents ack <session> [--host <id>] [--json]\n       ferryx-cli agents spawn --agent <id> --cwd <dir> [--parent <session>] [--workspace <id>] [--name <n>] [--prompt <text>] [--command <cmd> [--arg <a>]...] [--request-id <id>] [--host <id>] [--json]";

/// A CLI usage error: always exit 2, never contacts the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

fn take_flag(args: &mut Vec<String>, name: &str) -> Result<Option<String>, UsageError> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    if index + 1 >= args.len() {
        return Err(UsageError(format!("{name} needs a value")));
    }
    let value = args.remove(index + 1);
    args.remove(index);
    Ok(Some(value))
}

fn session_arg(args: &[String]) -> Result<String, UsageError> {
    let session = args
        .first()
        .ok_or_else(|| UsageError("a session id is required".into()))?;
    if !crate::agent_transcript::is_valid_session_id(session) {
        return Err(UsageError(format!("not a session id: {session}")));
    }
    Ok(session.clone())
}

/// One parsed `ferryx-cli agents` invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAgents {
    pub op: AgentControlOp,
    pub host_id: Option<String>,
}

/// Parse `ferryx-cli agents ...` (`args[0]` is the binary, `args[1]` is `agents`).
pub fn parse_agents_cli(args: &[String]) -> Result<ParsedAgents, UsageError> {
    if args.get(1).map(String::as_str) != Some("agents") {
        return Err(UsageError(AGENTS_USAGE.into()));
    }
    let command = args
        .get(2)
        .cloned()
        .ok_or_else(|| UsageError(AGENTS_USAGE.into()))?;
    // JSON is the only output format; --json is accepted so callers can state it explicitly.
    let mut rest: Vec<String> = args
        .iter()
        .skip(3)
        .filter(|arg| *arg != "--json")
        .cloned()
        .collect();
    let request_id = take_flag(&mut rest, "--request-id")?;
    let host_id = take_flag(&mut rest, "--host")?;
    let op = match command.as_str() {
        "list" => AgentControlOp::List,
        "read" => AgentControlOp::Read {
            session_id: session_arg(&rest)?,
        },
        "ack" => AgentControlOp::Acknowledge {
            session_id: session_arg(&rest)?,
            expected_episode: None,
        },
        "send" => {
            let session_id = session_arg(&rest)?;
            let text = rest
                .get(1..)
                .map(|words| words.join(" "))
                .unwrap_or_default();
            if text.trim().is_empty() || text.contains('\0') {
                return Err(UsageError("text must not be empty or contain NUL".into()));
            }
            AgentControlOp::Send {
                session_id,
                text,
                request_id: request_id.clone(),
            }
        }
        "answer" => {
            let prompt_id = take_flag(&mut rest, "--prompt")?
                .ok_or_else(|| UsageError("--prompt is required".into()))?;
            let screen_revision = take_flag(&mut rest, "--revision")?
                .ok_or_else(|| UsageError("--revision is required".into()))?;
            let option = take_flag(&mut rest, "--option")?;
            let options = take_flag(&mut rest, "--options")?;
            let text = take_flag(&mut rest, "--text")?;
            let answer = match (option, options, text) {
                (Some(index), None, None) => ReferencePromptAnswer {
                    option_index: Some(
                        index
                            .parse()
                            .map_err(|_| UsageError("--option must be a number".into()))?,
                    ),
                    ..Default::default()
                },
                (None, Some(list), None) => ReferencePromptAnswer {
                    option_indices: Some(
                        list.split(',')
                            .map(|item| item.trim().parse::<u32>())
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|_| {
                                UsageError("--options must be comma-separated numbers".into())
                            })?,
                    ),
                    ..Default::default()
                },
                (None, None, Some(text)) if !text.trim().is_empty() => ReferencePromptAnswer {
                    custom_text: Some(text),
                    ..Default::default()
                },
                _ => {
                    return Err(UsageError(
                        "give exactly one of --option, --options or a non-empty --text".into(),
                    ))
                }
            };
            AgentControlOp::Answer {
                session_id: session_arg(&rest)?,
                prompt_id,
                screen_revision,
                answer,
                request_id: request_id.clone(),
            }
        }
        "stop" => AgentControlOp::Stop {
            session_id: session_arg(&rest)?,
            request_id: request_id.clone(),
        },
        "wait" => {
            let until = take_flag(&mut rest, "--until")?
                .ok_or_else(|| UsageError("--until is required".into()))?;
            if !events::until_is_known(&until) {
                return Err(UsageError(
                    "--until must be working, blocked, idle, prompt or any".into(),
                ));
            }
            let instance = take_flag(&mut rest, "--instance")?;
            let after = match take_flag(&mut rest, "--after")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--after must be a number".into()))?,
                None => 0,
            };
            let after_revision = take_flag(&mut rest, "--revision")?;
            let timeout_ms = match take_flag(&mut rest, "--timeout-ms")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--timeout-ms must be a number".into()))?,
                None => 30_000,
            };
            AgentControlOp::Wait {
                session_id: session_arg(&rest)?,
                until,
                instance,
                after_revision,
                after,
                timeout_ms,
            }
        }
        "events" => {
            let instance = take_flag(&mut rest, "--instance")?;
            let after = match take_flag(&mut rest, "--after")? {
                Some(value) => value
                    .parse::<u64>()
                    .map_err(|_| UsageError("--after must be a number".into()))?,
                None => 0,
            };
            if !rest.is_empty() {
                return Err(UsageError(AGENTS_USAGE.into()));
            }
            AgentControlOp::Events { instance, after }
        }
        "spawn" => {
            let agent = take_flag(&mut rest, "--agent")?
                .filter(|agent| !agent.trim().is_empty())
                .ok_or_else(|| UsageError("--agent is required".into()))?;
            let cwd = take_flag(&mut rest, "--cwd")?
                .filter(|cwd| !cwd.trim().is_empty())
                .ok_or_else(|| UsageError("--cwd is required".into()))?;
            let parent_session_id = take_flag(&mut rest, "--parent")?;
            if let Some(parent) = &parent_session_id {
                if !crate::agent_transcript::is_valid_session_id(parent) {
                    return Err(UsageError(format!("not a session id: {parent}")));
                }
            }
            let workspace_id = take_flag(&mut rest, "--workspace")?;
            let name = take_flag(&mut rest, "--name")?;
            let prompt = take_flag(&mut rest, "--prompt")?;
            if prompt
                .as_deref()
                .is_some_and(|text| text.trim().is_empty() || text.contains('\0'))
            {
                return Err(UsageError(
                    "--prompt must not be empty or contain NUL".into(),
                ));
            }
            let command = take_flag(&mut rest, "--command")?;
            let mut args = Vec::new();
            while let Some(arg) = take_flag(&mut rest, "--arg")? {
                args.push(arg);
            }
            if command.is_none() && !args.is_empty() {
                return Err(UsageError("--arg needs --command".into()));
            }
            if !rest.is_empty() {
                return Err(UsageError(AGENTS_USAGE.into()));
            }
            AgentControlOp::Spawn {
                agent,
                cwd,
                workspace_id,
                parent_session_id,
                name,
                prompt,
                command,
                args,
                request_id: request_id
                    .clone()
                    .unwrap_or_else(|| format!("agent-spawn-{}", uuid::Uuid::new_v4())),
            }
        }
        _ => return Err(UsageError(AGENTS_USAGE.into())),
    };
    if request_id.is_some() && !op.is_input_mutation() {
        return Err(UsageError(
            "--request-id applies to send, answer, stop and spawn only".into(),
        ));
    }
    if let Some(host_id) = host_id.as_deref() {
        if host_id.trim().is_empty() {
            return Err(UsageError("--host needs a host id".into()));
        }
    }
    Ok(ParsedAgents { op, host_id })
}

fn cli_timeout(op: &AgentControlOp, remote: bool) -> std::time::Duration {
    // A remote call is a capability check (up to 30s) and then the forwarded request (60s for a
    // mutation, wait + 15s for a wait). The CLI must outlast that so the daemon, which knows
    // whether the request left, reports the outcome instead of a bare local timeout.
    let slack = if remote { 40_000 } else { 5_000 };
    let budget = match op {
        AgentControlOp::Wait { timeout_ms, .. } => std::time::Duration::from_millis(
            (*timeout_ms)
                .min(policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                .saturating_add(slack),
        ),
        _ => std::time::Duration::from_secs(60) + std::time::Duration::from_millis(slack - 5_000),
    };
    budget
        .max(std::time::Duration::from_secs(60))
        .min(std::time::Duration::from_secs(if remote {
            360
        } else {
            310
        }))
}

/// The JSON a failed command prints, and its exit code.
pub fn failure(code: &str, message: &str) -> (Value, i32) {
    (
        serde_json::json!({ "ok": false, "code": code, "message": message }),
        exit_code_for(code),
    )
}

#[cfg(unix)]
async fn connect_daemon() -> Result<tokio::net::UnixStream, (Value, i32)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    // A daemon from before the rename serves only the legacy socket.
    let path = crate::daemon::server::legacy_owner_socket_path()
        .unwrap_or_else(crate::daemon::server::get_socket_path);
    let not_running = || {
        let (value, _) = failure(
            "NOT_FOUND",
            &format!("no Ferryx daemon is listening at {}", path.display()),
        );
        (value, EXIT_NOT_FOUND)
    };
    let metadata = std::fs::symlink_metadata(&path).map_err(|_| not_running())?;
    // SAFETY: getuid takes no arguments, dereferences nothing and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err(failure(
            "FORBIDDEN",
            "the daemon socket is not a socket owned by this user",
        ));
    }
    tokio::net::UnixStream::connect(&path)
        .await
        .map_err(|_| not_running())
}

#[cfg(not(unix))]
async fn connect_daemon() -> Result<tokio::net::TcpStream, (Value, i32)> {
    let path = crate::daemon::server::get_socket_path();
    let not_running = || {
        let (value, _) = failure("NOT_FOUND", "no Ferryx daemon is listening");
        (value, EXIT_NOT_FOUND)
    };
    let port: u16 = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(not_running)?;
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| not_running())
}

/// Send one operation to the running daemon. Connect-only: never spawns, upgrades or retries.
///
/// A lost answer is `OPERATION_OUTCOME_UNKNOWN` and is not sent again. A peer that lacks the
/// capability required by `op` is refused before the request is written.
pub async fn request_daemon(op: AgentControlOp, host_id: Option<String>) -> (Value, i32) {
    let required = required_capability(&op, host_id.as_deref());
    let request = crate::daemon::protocol::DaemonRequest::AgentControl {
        request: op,
        host_id,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    match serde_json::to_value(&request) {
        Ok(request) => request_daemon_value(request, required).await,
        Err(error) => failure("INTERNAL", &error.to_string()),
    }
}

/// [`request_daemon`] for an `agentControl` request already rendered to JSON. `required` gates it
/// exactly as the typed path does.
pub async fn request_daemon_value(request: Value, required: &str) -> (Value, i32) {
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let stream = match connect_daemon().await {
        Ok(stream) => stream,
        Err(failed) => return failed,
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    async fn exchange<R, W>(
        reader: &mut BufReader<R>,
        writer: &mut W,
        request: &impl Serialize,
    ) -> Result<DaemonResponse, String>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut line = serde_json::to_string(request).map_err(|error| error.to_string())?;
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        writer.flush().await.map_err(|error| error.to_string())?;
        let mut response = String::new();
        if reader
            .read_line(&mut response)
            .await
            .map_err(|error| error.to_string())?
            == 0
        {
            return Err("the daemon closed the connection".into());
        }
        serde_json::from_str(response.trim())
            .map_err(|error| format!("unreadable daemon response: {error}"))
    }
    let handshake = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: crate::daemon::client::read_transport_token(),
    };
    match exchange(&mut reader, &mut write_half, &handshake).await {
        Ok(DaemonResponse::HandshakeOk { .. }) => {}
        Ok(DaemonResponse::ProtocolMismatch { .. }) => {
            return failure("UNSUPPORTED", "the daemon speaks another protocol version")
        }
        Ok(other) => {
            return failure(
                "UNSUPPORTED",
                &format!("unexpected handshake response: {other:?}"),
            )
        }
        Err(message) => return failure("INTERNAL", &message),
    }
    // Gate on the advertised capability: an older daemon never sees a request it cannot parse.
    match exchange(
        &mut reader,
        &mut write_half,
        &DaemonRequest::GetCapabilities,
    )
    .await
    {
        Ok(DaemonResponse::CapabilitiesOk { capabilities })
            if capability_advertised(&capabilities, required) => {}
        Ok(DaemonResponse::CapabilitiesOk { .. }) => {
            return failure(
                "UNSUPPORTED",
                &format!("this daemon does not advertise {required}"),
            )
        }
        Ok(other) => {
            return failure(
                "INTERNAL",
                &format!("unexpected capabilities response: {other:?}"),
            )
        }
        Err(message) => return failure("INTERNAL", &message),
    }
    match exchange(&mut reader, &mut write_half, &request).await {
        Ok(DaemonResponse::AgentControlOk { result }) => {
            let mut value = serde_json::json!({ "ok": true });
            if let (Some(out), Value::Object(fields)) = (value.as_object_mut(), result) {
                out.extend(fields);
            }
            (value, EXIT_OK)
        }
        Ok(DaemonResponse::Error { message, code, .. }) => {
            let code = code.unwrap_or_default();
            failure(if code.is_empty() { "INTERNAL" } else { &code }, &message)
        }
        Ok(other) => failure(
            "INTERNAL",
            &format!("unexpected daemon response: {other:?}"),
        ),
        Err(message) => failure("OPERATION_OUTCOME_UNKNOWN", &message),
    }
}

/// Run `ferryx-cli agents ...`: print one JSON value on stdout and return the exit code.
pub fn run_agents_cli(args: &[String]) -> i32 {
    let (value, code) = match parse_agents_cli(args) {
        Err(UsageError(message)) => {
            let (value, _) = failure("INVALID_REQUEST", &message);
            (value, EXIT_INVALID)
        }
        Ok(ParsedAgents { op, host_id }) => {
            let timeout = cli_timeout(&op, host_id.is_some());
            let mutates = op.is_input_mutation();
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime.block_on(async {
                match tokio::time::timeout(timeout, request_daemon(op, host_id)).await {
                    Ok(result) => result,
                    // A send, answer, or stop may already be applied: say so with the code a
                    // caller retries on (same request id), not a plain timeout.
                    Err(_) if mutates => failure("OPERATION_OUTCOME_UNKNOWN", "the daemon did not answer before the wait budget elapsed; the outcome is unknown, retry with the same request id"),
                    Err(_) => failure("TIMEOUT", "the daemon did not answer before the wait budget elapsed"),
                }
            }),
            Err(error) => failure("INTERNAL", &error.to_string()),
        }
        }
    };
    println!("{value}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_detect::AgentActivity;

    #[test]
    fn remote_cli_budget_outlasts_the_capability_check_and_the_forwarded_request() {
        let send = AgentControlOp::Stop {
            session_id: "s".into(),
            request_id: Some("r".into()),
        };
        assert!(cli_timeout(&send, true) >= std::time::Duration::from_secs(95));
        assert_eq!(
            cli_timeout(&send, false),
            std::time::Duration::from_secs(60)
        );
    }

    fn argv(words: &[&str]) -> Vec<String> {
        std::iter::once("ferryx-cli")
            .chain(words.iter().copied())
            .map(String::from)
            .collect()
    }

    fn report(state: &str, self_reported: bool) -> ProviderReport {
        ProviderReport {
            agent: Some("omo".into()),
            state: state.into(),
            self_reported,
            detail: None,
            outcome: None,
        }
    }

    #[test]
    fn the_request_round_trips_on_the_daemon_wire() {
        let request = crate::daemon::protocol::DaemonRequest::AgentControl {
            request: AgentControlOp::Send {
                session_id: "s-1".into(),
                text: "hi".into(),
                request_id: Some("r".into()),
            },
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json,
            r#"{"type":"agentControl","request":{"op":"send","sessionId":"s-1","text":"hi","requestId":"r"}}"#
        );
        let back: crate::daemon::protocol::DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(back, crate::daemon::protocol::DaemonRequest::AgentControl { request, host_id: None, .. } if request == AgentControlOp::Send { session_id: "s-1".into(), text: "hi".into(), request_id: Some("r".into()) })
        );
        let remote: crate::daemon::protocol::DaemonRequest = serde_json::from_str(
            r#"{"type":"agentControl","request":{"op":"list"},"hostId":"host-a"}"#,
        )
        .unwrap();
        // An older hub's request carries no fence and is never fenced; a supervisor's carries both.
        assert!(matches!(
            &remote,
            crate::daemon::protocol::DaemonRequest::AgentControl {
                supervisor_fence: None,
                supervisor_account: None,
                supervisor_id: None,
                ..
            }
        ));
        assert!(
            matches!(remote, crate::daemon::protocol::DaemonRequest::AgentControl { host_id: Some(host), .. } if host == "host-a")
        );
        let fenced = crate::daemon::protocol::DaemonRequest::AgentControl {
            request: AgentControlOp::List,
            host_id: None,
            supervisor_fence: Some(3),
            supervisor_account: Some("user-1".into()),
            supervisor_id: None,
        };
        let json = serde_json::to_string(&fenced).unwrap();
        assert_eq!(
            json,
            r#"{"type":"agentControl","request":{"op":"list"},"supervisorFence":3,"supervisorAccount":"user-1"}"#
        );
    }

    #[test]
    fn error_codes_map_to_the_gateway_exit_codes() {
        assert_eq!(exit_code_for("INVALID_REQUEST"), 2);
        assert_eq!(exit_code_for("PAYLOAD_TOO_LARGE"), 2);
        assert_eq!(exit_code_for("NOT_FOUND"), 3);
        assert_eq!(exit_code_for("TARGET_EXPIRED"), 3);
        assert_eq!(exit_code_for("REQUEST_CONFLICT"), 4);
        assert_eq!(exit_code_for("UNSUPPORTED"), 4);
        assert_eq!(exit_code_for("OPERATION_OUTCOME_UNKNOWN"), 5);
        assert_eq!(exit_code_for("TIMEOUT"), 5);
    }

    #[test]
    fn the_cli_refuses_bad_input_before_contacting_a_daemon() {
        assert!(parse_agents_cli(&argv(&["agents", "send", "s-1", "  "])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "send", "s-1"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "read"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "read", "../x"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "frobnicate"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "list", "--request-id", "x"])).is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents",
            "answer",
            "s-1",
            "--prompt",
            "p",
            "--revision",
            "r"
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents",
            "answer",
            "s-1",
            "--prompt",
            "p",
            "--revision",
            "r",
            "--option",
            "1",
            "--text",
            "x"
        ]))
        .is_err());
    }

    #[test]
    fn the_cli_parses_every_operation() {
        assert_eq!(
            parse_agents_cli(&argv(&["agents", "list", "--json"]))
                .unwrap()
                .op,
            AgentControlOp::List
        );
        assert_eq!(
            parse_agents_cli(&argv(&[
                "agents",
                "send",
                "s-1",
                "echo",
                "hi",
                "--request-id",
                "r1"
            ]))
            .unwrap()
            .op,
            AgentControlOp::Send {
                session_id: "s-1".into(),
                text: "echo hi".into(),
                request_id: Some("r1".into())
            }
        );
        assert_eq!(
            parse_agents_cli(&argv(&[
                "agents",
                "answer",
                "s-1",
                "--prompt",
                "p",
                "--revision",
                "r",
                "--options",
                "0,2"
            ]))
            .unwrap()
            .op,
            AgentControlOp::Answer {
                session_id: "s-1".into(),
                prompt_id: "p".into(),
                screen_revision: "r".into(),
                answer: ReferencePromptAnswer {
                    option_indices: Some(vec![0, 2]),
                    ..Default::default()
                },
                request_id: None,
            }
        );
        assert_eq!(
            parse_agents_cli(&argv(&["agents", "stop", "s-1"]))
                .unwrap()
                .op,
            AgentControlOp::Stop {
                session_id: "s-1".into(),
                request_id: None
            }
        );
        let waited = parse_agents_cli(&argv(&[
            "agents",
            "wait",
            "s-1",
            "--until",
            "idle",
            "--instance",
            "epoch-1",
            "--after",
            "4",
            "--timeout-ms",
            "1500",
            "--host",
            "hub",
        ]))
        .unwrap();
        assert_eq!(waited.host_id.as_deref(), Some("hub"));
        assert_eq!(
            waited.op,
            AgentControlOp::Wait {
                session_id: "s-1".into(),
                until: "idle".into(),
                instance: Some("epoch-1".into()),
                after_revision: None,
                after: 4,
                timeout_ms: 1500
            }
        );
        assert_eq!(
            parse_agents_cli(&argv(&[
                "agents",
                "events",
                "--instance",
                "epoch-1",
                "--after",
                "9"
            ]))
            .unwrap()
            .op,
            AgentControlOp::Events {
                instance: Some("epoch-1".into()),
                after: 9
            }
        );
    }

    #[test]
    fn a_v1_only_peer_keeps_local_control_and_refuses_remote_and_wait() {
        let advertised = vec![AGENT_CONTROL_CAPABILITY.to_string()];
        assert!(capability_advertised(
            &advertised,
            required_capability(&AgentControlOp::List, None)
        ));
        assert!(!capability_advertised(
            &advertised,
            required_capability(&AgentControlOp::List, Some("other-host"))
        ));
        assert!(!capability_advertised(
            &advertised,
            required_capability(
                &AgentControlOp::Wait {
                    session_id: "s-1".into(),
                    until: "idle".into(),
                    instance: None,
                    after_revision: None,
                    after: 0,
                    timeout_ms: 1_000,
                },
                None,
            )
        ));
        assert!(!capability_advertised(
            &[AGENT_CONTROL_REMOTE_CAPABILITY.to_string()],
            required_capability(
                &AgentControlOp::Events {
                    instance: None,
                    after: 0
                },
                None
            )
        ));
        assert!(capability_advertised(
            &[AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY.to_string()],
            required_capability(
                &AgentControlOp::Events {
                    instance: None,
                    after: 0
                },
                None
            )
        ));
    }

    #[test]
    fn ack_parses_and_needs_the_ack_capability_locally_and_remotely() {
        let parsed = parse_agents_cli(&argv(&["agents", "ack", "s-1", "--host", "hub"])).unwrap();
        assert_eq!(
            parsed.op,
            AgentControlOp::Acknowledge {
                session_id: "s-1".into(),
                expected_episode: None
            }
        );
        assert_eq!(parsed.host_id.as_deref(), Some("hub"));
        assert!(parse_agents_cli(&argv(&["agents", "ack"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "ack", "s-1", "--request-id", "r"])).is_err());
        assert!(
            !parsed.op.is_input_mutation(),
            "an ack never types into the pane"
        );
        assert_eq!(
            required_capability(&parsed.op, None),
            AGENT_CONTROL_ACK_CAPABILITY
        );
        assert_eq!(
            required_capability(&parsed.op, Some("hub")),
            AGENT_CONTROL_ACK_CAPABILITY
        );
        let older = vec![
            AGENT_CONTROL_CAPABILITY.to_string(),
            AGENT_CONTROL_REMOTE_CAPABILITY.to_string(),
        ];
        assert!(!capability_advertised(
            &older,
            required_capability(&parsed.op, None)
        ));
        let json = serde_json::to_string(&parsed.op).unwrap();
        assert_eq!(json, r#"{"op":"acknowledge","sessionId":"s-1"}"#);
    }

    #[test]
    fn a_self_reported_provider_state_wins_over_the_screen() {
        let status = derive_status(
            Some(&report("working", true)),
            Some(AgentActivity::Idle),
            false,
        );
        assert_eq!(
            status,
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Working,
                source: AgentStateSource::Provider
            }
        );
        let waiting = derive_status(Some(&report("waiting", true)), None, false);
        assert_eq!(waiting.state, AgentControlState::Blocked);
    }

    #[test]
    fn a_protocol_report_wins_over_the_screen() {
        use crate::daemon::protocol::AgentStateOrigin;
        let protocol = report("working", AgentStateOrigin::Protocol.is_provider_report());
        let status = derive_status(Some(&protocol), Some(AgentActivity::Idle), false);
        assert_eq!(
            status,
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Working,
                source: AgentStateSource::Provider
            }
        );
        let released = report(
            "working",
            AgentStateOrigin::ProcessReleased.is_provider_report(),
        );
        assert_eq!(
            derive_status(Some(&released), Some(AgentActivity::Idle), false).source,
            AgentStateSource::Screen
        );
    }

    #[test]
    fn a_released_report_falls_back_to_the_screen() {
        let status = derive_status(
            Some(&report("idle", false)),
            Some(AgentActivity::Working),
            false,
        );
        assert_eq!(
            status,
            DerivedStatus {
                tier: AgentTier::Screen,
                state: AgentControlState::Working,
                source: AgentStateSource::Screen
            }
        );
    }

    #[test]
    fn a_pending_prompt_is_always_blocked() {
        assert_eq!(
            derive_status(Some(&report("working", true)), None, true),
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Blocked,
                source: AgentStateSource::Screen
            },
            "the block was read from the screen, not reported by the provider"
        );
        assert_eq!(
            derive_status(Some(&report("waiting", true)), None, true),
            DerivedStatus {
                tier: AgentTier::Native,
                state: AgentControlState::Blocked,
                source: AgentStateSource::Provider
            },
            "the provider said it waits; the screen only shows what for"
        );
        let screen_only = derive_status(None, Some(AgentActivity::Idle), true);
        assert_eq!(
            (screen_only.state, screen_only.source),
            (AgentControlState::Blocked, AgentStateSource::Screen)
        );
    }

    #[test]
    fn spawn_parses_its_flags_and_mints_a_request_id() {
        let parsed = parse_agents_cli(&argv(&[
            "agents",
            "spawn",
            "--agent",
            "claude",
            "--cwd",
            "/tmp/w",
            "--parent",
            "s-1",
            "--name",
            "helper",
            "--prompt",
            "fix it",
            "--command",
            "claude",
            "--arg",
            "--model",
            "--arg",
            "opus",
            "--json",
        ]))
        .unwrap();
        let AgentControlOp::Spawn {
            agent,
            cwd,
            parent_session_id,
            name,
            prompt,
            command,
            args,
            request_id,
            workspace_id,
        } = parsed.op
        else {
            panic!("not a spawn");
        };
        assert_eq!((agent.as_str(), cwd.as_str()), ("claude", "/tmp/w"));
        assert_eq!(parent_session_id.as_deref(), Some("s-1"));
        assert_eq!(
            (name.as_deref(), prompt.as_deref()),
            (Some("helper"), Some("fix it"))
        );
        assert_eq!(command.as_deref(), Some("claude"));
        assert_eq!(args, vec!["--model".to_string(), "opus".to_string()]);
        assert!(request_id.starts_with("agent-spawn-"));
        assert_eq!(workspace_id, None);
        let explicit = parse_agents_cli(&argv(&[
            "agents",
            "spawn",
            "--agent",
            "codex",
            "--cwd",
            "/w",
            "--request-id",
            "r9",
        ]))
        .unwrap();
        assert!(
            matches!(explicit.op, AgentControlOp::Spawn { ref request_id, .. } if request_id == "r9")
        );
        assert!(explicit.op.is_input_mutation());
    }

    #[test]
    fn spawn_refuses_bad_flags_before_contacting_a_daemon() {
        assert!(parse_agents_cli(&argv(&["agents", "spawn", "--cwd", "/w"])).is_err());
        assert!(parse_agents_cli(&argv(&["agents", "spawn", "--agent", "claude"])).is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "--parent", "../x"
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "--arg", "x"
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "--prompt", " "
        ]))
        .is_err());
        assert!(parse_agents_cli(&argv(&[
            "agents", "spawn", "--agent", "claude", "--cwd", "/w", "stray"
        ]))
        .is_err());
    }

    #[test]
    fn spawn_requires_its_own_capability_locally_and_on_a_host() {
        let op = AgentControlOp::Spawn {
            agent: "claude".into(),
            cwd: "/w".into(),
            workspace_id: None,
            parent_session_id: None,
            name: None,
            prompt: None,
            command: None,
            args: Vec::new(),
            request_id: "r".into(),
        };
        assert_eq!(
            required_capability(&op, None),
            AGENT_CONTROL_SPAWN_CAPABILITY
        );
        assert_eq!(
            required_capability(&op, Some("host-a")),
            AGENT_CONTROL_SPAWN_CAPABILITY
        );
        let older = vec![
            AGENT_CONTROL_CAPABILITY.to_string(),
            AGENT_CONTROL_REMOTE_CAPABILITY.to_string(),
            AGENT_CONTROL_RECEIPTS_CAPABILITY.to_string(),
        ];
        assert!(!capability_advertised(
            &older,
            required_capability(&op, Some("host-a"))
        ));
        let json = serde_json::to_value(&op).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "op": "spawn", "agent": "claude", "cwd": "/w", "requestId": "r" })
        );
    }

    #[test]
    fn spawn_depth_cap_refuses_a_third_level() {
        assert_eq!(spawn_child_depth(None, 0), Ok(1));
        let first = Lineage {
            parent: "root".into(),
            depth: 1,
            name: None,
        };
        assert_eq!(spawn_child_depth(Some(&first), 0), Ok(2));
        let second = Lineage {
            parent: "first".into(),
            depth: 2,
            name: None,
        };
        assert!(
            spawn_child_depth(Some(&second), 0).is_err(),
            "a third level is refused"
        );
    }

    #[test]
    fn spawn_child_cap_refuses_a_ninth_live_child() {
        assert_eq!(spawn_child_depth(None, SPAWN_MAX_CHILDREN - 1), Ok(1));
        assert!(spawn_child_depth(None, SPAWN_MAX_CHILDREN).is_err());
    }

    #[test]
    fn spawn_limit_exits_refused() {
        assert_eq!(exit_code_for(SPAWN_LIMIT_CODE), EXIT_REFUSED);
    }

    #[test]
    fn nothing_known_is_unknown_not_idle() {
        assert_eq!(
            derive_status(None, None, false),
            DerivedStatus {
                tier: AgentTier::Screen,
                state: AgentControlState::Unknown,
                source: AgentStateSource::None
            }
        );
    }

    #[test]
    fn the_request_round_trips_team_machine_payloads() {
        let send = ScheduledSendPayload {
            request_id: "r-1".into(),
            session_id: "s-1".into(),
            text: "go on".into(),
            mode: SendMode::AtMs(1_700_000_000_000),
        };
        let json = serde_json::to_value(&send).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"requestId":"r-1","sessionId":"s-1","text":"go on","mode":{"atMs":1_700_000_000_000_u64}})
        );
        assert_eq!(
            serde_json::from_value::<ScheduledSendPayload>(json).unwrap(),
            send
        );
        for (mode, wire) in [
            (SendMode::Interrupt, "interrupt"),
            (SendMode::AfterTurn, "afterTurn"),
            (SendMode::NextWake, "nextWake"),
        ] {
            assert_eq!(serde_json::to_value(mode).unwrap(), serde_json::json!(wire));
        }

        // Unset optional fields stay off the wire.
        let ask = AskPayload {
            request_id: "r-2".into(),
            session_id: "s-1".into(),
            question: "Ship it?".into(),
            options: Vec::new(),
            expires_at_ms: None,
            hold: AskHold::default(),
        };
        assert_eq!(
            serde_json::to_value(&ask).unwrap(),
            serde_json::json!({"requestId":"r-2","sessionId":"s-1","question":"Ship it?"})
        );
        let triage: TriagePayload = serde_json::from_value(
            serde_json::json!({"requestId":"r-3","sessionId":"s-1","state":"snoozed","snoozeUntilMs":5}),
        )
        .unwrap();
        assert_eq!(triage.state, TriageState::Snoozed);

        // A payload without its request id is refused, never defaulted.
        assert!(serde_json::from_value::<InboxAnswerPayload>(
            serde_json::json!({"askId":"a-1","answer":"yes"})
        )
        .is_err());
        assert!(serde_json::from_value::<HostResourcesPayload>(serde_json::json!({})).is_err());
    }

    #[test]
    fn the_mutation_class_of_team_machine_ops_is_frozen() {
        assert!(!TeamMachineOp::Ask.is_input_mutation());
        assert!(!TeamMachineOp::HostResources.is_input_mutation());
        assert!(TeamMachineOp::ScheduledSend.is_input_mutation());
        for op in [
            TeamMachineOp::InboxAnswer,
            TeamMachineOp::Triage,
            TeamMachineOp::InboxCancel,
        ] {
            assert!(!op.is_input_mutation(), "{op:?}");
            assert!(op.is_state_mutation(), "{op:?}");
        }
        assert!(!TeamMachineOp::HostResources.is_state_mutation());
        for op in TeamMachineOp::ALL {
            assert!(
                !(op.is_input_mutation() && op.is_state_mutation()),
                "{op:?}"
            );
        }
    }

    #[test]
    fn host_resources_is_a_read_gated_by_resource_pressure() {
        let op: AgentControlOp =
            serde_json::from_value(serde_json::json!({"op": "hostResources", "requestId": "r-1"}))
                .unwrap();
        assert_eq!(
            op,
            AgentControlOp::HostResources(HostResourcesPayload {
                request_id: "r-1".into()
            })
        );
        assert_eq!(op.team_machine_op(), Some(TeamMachineOp::HostResources));
        assert!(!op.is_input_mutation());
        assert_eq!(op.mutation_request_id(), None);
        assert_eq!(op.team_session_id(), None);
        assert_eq!(
            required_capability(&op, Some("other-host")),
            crate::daemon::protocol::RESOURCE_PRESSURE_V1
        );
        assert_eq!(policy::audit_op_name(&op), "hostResources");
        assert_eq!(policy::audit_session(&op), None);
        assert_eq!(policy::audit_text(&op), None);
    }
}
