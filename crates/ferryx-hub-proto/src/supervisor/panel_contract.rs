//! Pure wire DTOs and attention classification shared between the supervisor panel,
//! daemon fleet watcher, and remote gateway.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ProtoError;

/// Handle of one session on one computer: `<hostId>:<backendSessionId>`.
///
/// The host id never contains `:`; the backend session id may.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionRef(String);

impl SessionRef {
    fn split_at(raw: &str) -> Option<usize> {
        let first = raw.find(':')?;
        if raw[first..].starts_with("://") {
            let marker = raw[first + 3..].find("/host/")? + first + 3 + "/host/".len();
            return raw[marker..].find(':').map(|colon| marker + colon);
        }
        Some(first)
    }

    /// Builds a ref from its two parts.
    pub fn new(host_id: &str, backend_session_id: &str) -> Self {
        Self(format!("{host_id}:{backend_session_id}"))
    }

    /// Parses `<hostId>:<backendSessionId>`; both parts must be non-empty.
    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        match Self::split_at(raw).map(|at| (&raw[..at], &raw[at + 1..])) {
            Some((host, backend)) if !host.is_empty() && !backend.is_empty() => {
                Ok(Self(raw.to_string()))
            }
            _ => Err(ProtoError::message(format!("invalid session ref: {raw}"))),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn host_id(&self) -> &str {
        Self::split_at(&self.0).map_or("", |at| &self.0[..at])
    }

    pub fn backend_session_id(&self) -> &str {
        Self::split_at(&self.0).map_or("", |at| &self.0[at + 1..])
    }
}

impl fmt::Display for SessionRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the health classifier decided about one session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum HealthKind {
    Healthy,
    #[serde(rename_all = "camelCase")]
    UpstreamError {
        status: Option<u16>,
    },
    #[serde(rename_all = "camelCase")]
    Quota {
        reset_at_ms: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    Stalled {
        since_ms: i64,
    },
    #[serde(rename_all = "camelCase")]
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHealth {
    pub session_ref: SessionRef,
    pub kind: HealthKind,
    pub observed_at_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptOrigin {
    #[default]
    Screen,
    Hook,
    Osc,
    WorkerBlocked,
    InboxAsk,
    InboxSecret,
}

/// Public encryption metadata only; secret values never enter the panel contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretPromptMeta {
    pub name: String,
    pub ephemeral_pubkey_b64: String,
    pub machine_attach_pubkey_b64: String,
}

/// A session prompt. `kind` is `question` | `permission` | `approval`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPrompt {
    pub prompt_id: String,
    pub kind: String,
    pub question: String,
    pub command: Option<String>,
    pub options: Vec<String>,
    pub screen_revision: Option<String>,
    /// The option a typed answer goes to, when the prompt takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_option_index: Option<u32>,
    #[serde(default)]
    pub origin: PromptOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_key: Option<String>,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_meta: Option<SecretPromptMeta>,
}

/// One session of the fleet as clients see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetSession {
    pub session_ref: SessionRef,
    pub host_id: String,
    pub host_label: String,
    pub title: String,
    pub cwd: String,
    pub agent: String,
    pub state: String,
    pub state_source: String,
    #[serde(default)]
    pub screen_readable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_sequence: Option<u64>,
    /// When the agent running in the session last reported its own state (epoch ms on the
    /// session's host). A repaint, a lease renewal or a read mark never moves it. Absent while
    /// the agent has reported nothing, and from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_reported_at_ms: Option<i64>,
    /// Whether the agent was seen leaving the pane, which keeps the agent's name, and none was seen
    /// there since: what is typed there goes to the shell or whatever program is in front now.
    /// Absent from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_released: Option<bool>,
    /// Whether the session's host sees the agent in the pane now: it lists its process, or the
    /// text on the screen is that agent's. An agent whose exit nobody saw is neither released nor
    /// present. Absent from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_present: Option<bool>,
    /// When the session's terminal last printed anything (epoch ms on the session's host), a
    /// title or a redrawn spinner included. Absent from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_at_ms: Option<i64>,
    /// Whether the session's screen shows a running turn. An agent reports no end for a turn the
    /// owner interrupts, so its own `working` alone does not prove one. Absent from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_working: Option<bool>,
    pub state_since_ms: Option<i64>,
    pub screen_changed_at_ms: Option<i64>,
    pub pending_prompt: Option<PendingPrompt>,
    pub last_assistant_line: Option<String>,
    pub updated_at_ms: i64,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthKind>,
    /// Which failed turn a `quota` or `upstreamError` in `health` names. The same failure read
    /// again keeps its id and a later one has another. Absent without one and from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_id: Option<String>,
    /// When that turn failed (epoch ms on the session's host), if the session itself ran it.
    /// Absent for a failure that was already in a conversation reopened here, for one from
    /// before the host's daemon started, and from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_at_ms: Option<i64>,
    /// The agent's own id of the conversation open in the session. Absent while the session's host
    /// does not know it, and from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<Attention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_stale: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_resource_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_held: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupervised: Option<Unsupervised>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Unsupervised {
    HostUnreachable,
    UnknownAgent,
    NoAgentEvents,
    /// The agent reports its state, but the prompt it waits on is known only from its screen.
    PromptNotReported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionDemand {
    None,
    Question,
    Approval,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionActivity {
    Working,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionCompletion {
    Reported,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionRead {
    Read,
    Unread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionOwnership {
    Owner,
    Delegated,
    Supervisor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionAxes {
    pub demand: AttentionDemand,
    pub activity: AttentionActivity,
    pub completion: AttentionCompletion,
    pub read: AttentionRead,
    pub ownership: AttentionOwnership,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionGroup {
    NeedsYou,
    Unread,
    Working,
    Seen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attention {
    pub axes: AttentionAxes,
    pub group: AttentionGroup,
}

impl Attention {
    pub fn of(axes: AttentionAxes) -> Self {
        Self {
            axes,
            group: attention_group(&axes),
        }
    }
}

pub fn attention_group(axes: &AttentionAxes) -> AttentionGroup {
    if axes.ownership == AttentionOwnership::Supervisor {
        return if axes.activity == AttentionActivity::Working {
            AttentionGroup::Working
        } else {
            AttentionGroup::Seen
        };
    }
    if axes.demand != AttentionDemand::None {
        return match axes.read {
            AttentionRead::Unread => AttentionGroup::NeedsYou,
            AttentionRead::Read => AttentionGroup::Seen,
        };
    }
    if axes.activity == AttentionActivity::Working {
        return AttentionGroup::Working;
    }
    if axes.completion == AttentionCompletion::Reported && axes.read == AttentionRead::Unread {
        return AttentionGroup::Unread;
    }
    AttentionGroup::Seen
}

pub fn effective_attention_group(
    axes: &AttentionAxes,
    settled_for_episode: bool,
    snoozed_active: bool,
) -> AttentionGroup {
    if axes.demand != AttentionDemand::None {
        return AttentionGroup::NeedsYou;
    }
    let group = attention_group(axes);
    if group == AttentionGroup::Unread && (settled_for_episode || snoozed_active) {
        AttentionGroup::Seen
    } else {
        group
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActionKind {
    Answered,
    Retried,
    Resumed,
    Cancelled,
    Stopped,
    RuleChanged,
    Finished,
    Escalated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRef {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoHandle {
    pub kind: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTriageUndo {
    pub session_id: String,
    pub expected_episode: String,
    pub expected_revision: u64,
    pub previous_settled_at_ms: Option<u64>,
    pub previous_snooze_until_ms: Option<u64>,
}

pub const SESSION_TRIAGE_UNDO_KIND: &str = "sessionTriage";

impl UndoHandle {
    pub fn session_triage(data: &SessionTriageUndo) -> Self {
        Self {
            kind: SESSION_TRIAGE_UNDO_KIND.to_owned(),
            payload: serde_json::json!({
                "sessionId": data.session_id,
                "expectedEpisode": data.expected_episode,
                "expectedRevision": data.expected_revision,
                "previousSettledAtMs": data.previous_settled_at_ms,
                "previousSnoozeUntilMs": data.previous_snooze_until_ms,
            }),
        }
    }

    pub fn as_session_triage(&self) -> Option<SessionTriageUndo> {
        if self.kind != SESSION_TRIAGE_UNDO_KIND {
            return None;
        }
        serde_json::from_value(self.payload.clone()).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionEntry {
    pub id: i64,
    pub incident_key: String,
    pub session_ref: Option<SessionRef>,
    pub kind: ActionKind,
    pub summary: String,
    pub basis: String,
    pub evidence: Vec<EvidenceRef>,
    pub undo: Option<UndoHandle>,
    pub live: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Escalation {
    pub session_ref: SessionRef,
    pub prompt: PendingPrompt,
    /// The option the supervisor recommends; absent when it recommends none (a spend offer
    /// with no option that reads as declining it), which no one-tap answer can then pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_index: Option<usize>,
    pub reason: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AnswerDecision {
    #[serde(rename_all = "camelCase")]
    Answer { option_index: usize, basis: String },
    #[serde(rename_all = "camelCase")]
    Escalate {
        recommended_index: usize,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleKind {
    UpstreamRetry,
    StallRestart,
    QuotaResume,
    AskBeforeIrreversible,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleScope {
    pub repo: Option<String>,
    pub host_id: Option<String>,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandingRule {
    pub id: i64,
    pub scope: RuleScope,
    pub kind: RuleKind,
    pub params: serde_json::Value,
    pub created_from_message_id: Option<String>,
    pub created_at_ms: i64,
}

pub fn default_rules() -> Vec<StandingRule> {
    let rule = |id, kind, params| StandingRule {
        id,
        scope: RuleScope::default(),
        kind,
        params,
        created_from_message_id: None,
        created_at_ms: 0,
    };
    vec![
        rule(
            1,
            RuleKind::UpstreamRetry,
            serde_json::json!({ "backoffSecs": [60, 120, 300, 600], "thenEverySecs": 600 }),
        ),
        rule(
            2,
            RuleKind::StallRestart,
            serde_json::json!({ "thresholdSecs": 300, "maxRestarts": 1 }),
        ),
        rule(
            3,
            RuleKind::QuotaResume,
            serde_json::json!({ "fallbackSecs": 600, "nextAccount": false }),
        ),
        rule(
            4,
            RuleKind::AskBeforeIrreversible,
            serde_json::json!({ "enabled": true }),
        ),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkOrigin {
    Owner,
    Cron,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TypedReading {
    pub fresh_fault: bool,
    /// Since when the hub has seen the session's turn run without an agent report or any output:
    /// the quiet clock a stall is judged on. `None` before the first typed event.
    pub quiet_since_ms: Option<i64>,
}
