//! Frozen shared contract for the autonomous supervisor and its panel.
//!
//! Types and signatures only; every worker builds against this file and the UI mirror in
//! `ui/src/lib/supervisorPanel/contract.ts`. Wire shape is camelCase. The full list of routes,
//! commands and events is in `docs/plans/SUPERVISOR_PANEL_CONTRACT.md`.
//! Plan: `docs/plans/SUPERVISOR_AUTONOMY_PANEL_PLAN_2026-11-02.md`.
use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{HubError, Result};

/// Handle of one session on one computer: `<hostId>:<backendSessionId>`.
///
/// The host id never contains `:`; the backend session id may.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionRef(String);

impl SessionRef {
    /// Where the host id ends. A local host id has no `:`, so the first one splits. A paired
    /// computer's id is its URL (`https://relay:443/host/<machine>`, the machine part
    /// percent-encoded so it has no `:`), so its ref splits at the first `:` after `/host/`.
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
    pub fn parse(raw: &str) -> Result<Self> {
        match Self::split_at(raw).map(|at| (&raw[..at], &raw[at + 1..])) {
            Some((host, backend)) if !host.is_empty() && !backend.is_empty() => {
                Ok(Self(raw.to_string()))
            }
            _ => Err(HubError::message(format!("invalid session ref: {raw}"))),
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
///
/// `state` is `working` | `blocked` | `idle` | `unknown`. `state_since_ms` and
/// `screen_changed_at_ms` are the daemon's `stateSince` / `screenChangedAt` (ms epoch).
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
    /// Wire/JSON compatibility for older fleet peers. Supervisor decisions never read this:
    /// only typed agent events can carry a trustworthy state.
    #[serde(default)]
    pub screen_readable: bool,
    /// Sequence of the newest typed agent event (mhc RPC or Ferryx agent hook / agent-state
    /// Observation ingress). `None` means the session has no typed provenance: observe-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_sequence: Option<u64>,
    /// When the agent running in the session last reported its own state (epoch ms on the
    /// session's host). A repaint, a lease renewal or a read mark never moves it. Absent while
    /// the agent has reported nothing, and from older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_reported_at_ms: Option<i64>,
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
    /// What daemon telemetry alone says about the session's health. Only `failed` is produced
    /// today: the agent process left the pane in the middle of a turn. Absent from older peers.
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
    /// The session's attention axes and the group [`attention_group`] judged from them. Absent
    /// from older peers, which clients map from `state` themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<Attention>,
    /// Why the session stopped, in one line (its question, else the agent's last line, else the
    /// stop cause). Absent from older peers and for a pane with nothing to say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The git branch checked out in the session's worktree, when the pane is a local one on a
    /// branch. Absent from older peers, remote/SSH panes and a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
    /// The turn's outcome: `done` or `error`.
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
    /// Why the supervisor cannot answer or recover this session. Absent when it can, and from
    /// older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupervised: Option<Unsupervised>,
}

/// Why the supervisor can only show a session: every other one is answered and recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Unsupervised {
    /// The session's computer is not answering, so nothing about it is current.
    HostUnreachable,
    /// An agent the supervisor has no answer or recovery rules for.
    UnknownAgent,
    /// The agent has reported no event of its own: only its screen is known, which is never
    /// acted on.
    NoAgentEvents,
    /// The agent reports its state, but the prompt it waits on is known only from its screen.
    PromptNotReported,
}

/// What the session waits on the owner for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionDemand {
    None,
    Question,
    Approval,
    Error,
}

/// Whether the agent is running a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionActivity {
    Working,
    Stopped,
    Unknown,
}

/// Whether the agent's last turn ended since it last worked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionCompletion {
    Reported,
    None,
}

/// Whether the owner has looked at the session's current episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionRead {
    Read,
    Unread,
}

/// Who acts on the session next. A daemon only reports `owner` or `delegated`; the hub sets
/// `supervisor` while it handles the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionOwnership {
    Owner,
    Delegated,
    Supervisor,
}

/// The independent facts the attention group is judged from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionAxes {
    pub demand: AttentionDemand,
    pub activity: AttentionActivity,
    pub completion: AttentionCompletion,
    pub read: AttentionRead,
    pub ownership: AttentionOwnership,
}

/// The one group every surface shows a session under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttentionGroup {
    NeedsYou,
    Unread,
    Working,
    Seen,
}

/// A session's axes with the group judged from them.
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

/// The only judgment of a session's attention group; every surface renders its result.
///
/// In order: (1) a session the supervisor handles is working or seen, never an owner ping (an
/// escalation hands it back to the owner before this runs); (2) an open demand needs the owner
/// until its episode is read, and is seen after that until a new episode, without being
/// answered; (3) a running turn is
/// working; (4) a reported completion is unread until read; (5) everything else is seen.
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

/// Applies triage only to unread completions of the current episode. Demands wake immediately.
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

/// Proof behind a claim: a delivery receipt, a state-transition sequence, a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceRef {
    pub kind: String,
    pub id: String,
}

/// How to reverse an action; `kind` selects the handler, `payload` is its input.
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

/// One action-log line. One row per incident, updated in place (`incident_key`).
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
    /// True while the incident is still being handled (shown under "I'm handling").
    pub live: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// A decision for the owner. The recommendation is mandatory by type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Escalation {
    pub session_ref: SessionRef,
    pub prompt: PendingPrompt,
    pub recommended_index: usize,
    pub reason: String,
    pub created_at_ms: i64,
}

/// Outcome of the answer-on-behalf step.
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

/// Where a rule applies; every `None` field means "any".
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

/// The D2 defaults, in effect with no instruction. Ids 1-4; storage may renumber on seed.
///
/// Params shapes (seconds):
/// - `upstreamRetry`: `{"backoffSecs":[60,120,300,600],"thenEverySecs":600}`
/// - `stallRestart`: `{"thresholdSecs":300,"maxRestarts":1}`
/// - `quotaResume`: `{"fallbackSecs":600,"nextAccount":false}` (`nextAccount` is optional)
/// - `askBeforeIrreversible`: `{"enabled":true}`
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

/// Everything the Supervisor panel renders, in one snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelSnapshot {
    pub decisions: Vec<Escalation>,
    /// Live action entries (`live == true`).
    pub handling: Vec<ActionEntry>,
    pub sessions: Vec<FleetSession>,
    /// Paired computers whose sessions the supervisor cannot see at all: paired without the
    /// permission to act on the whole computer. Their labels, for the owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupervised_hosts: Vec<String>,
    pub log: Vec<ActionEntry>,
    pub rules: Vec<StandingRule>,
    pub paused: bool,
    pub setup_required: bool,
    /// Every supervisor goal the owner should see: the open ones and the ones completed or
    /// cancelled in the panel's window. Absent from an older hub's snapshot.
    #[serde(default)]
    pub work: Vec<WorkItem>,
    /// The pull-request lane with its typed status ([`crate::supervisor::pr_lane::PrLane::feed`]),
    /// each PR with its individual checks. Absent before the first refresh and from an older
    /// hub's snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_lane: Option<crate::supervisor::pr_lane::PrLaneFeed>,
}

/// Who a supervisor goal is for: the owner asked for it, or the hub opened it to fix a cron job
/// or for other work of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkOrigin {
    Owner,
    Cron,
    System,
}

/// One supervisor goal in the panel's work list, with what done means for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkItem {
    pub goal_id: String,
    pub title: String,
    pub run_state: super::RunState,
    pub origin: WorkOrigin,
    /// The goal's requirement texts, in the order they were set.
    pub done_means: Vec<String>,
    /// Why the goal is in its state (`supervisor_goals.state_detail`).
    pub detail: Option<String>,
    pub updated_at_ms: i64,
}

/// Text sent to resume a session after a retry or cancel. `None`: unknown agent, escalate.
pub fn resume_text(agent: &str) -> Option<&'static str> {
    crate::lanes::oversight::Backend::of_pane(agent, true).resume_text()
}

/// Persisted action log (task 2).
#[async_trait]
pub trait ActionLog: Send + Sync {
    /// Inserts a new incident row or updates the existing row with the same `incident_key`
    /// in place; returns the stored row.
    async fn upsert_incident(&self, entry: ActionEntry) -> Result<ActionEntry>;
    /// Entries with `updated_at_ms >= since_ms`, newest first.
    async fn list_today(&self, since_ms: i64) -> Result<Vec<ActionEntry>>;
    /// Clears the undo handle of entry `id` after its undo ran.
    async fn mark_undone(&self, id: i64, now_ms: i64) -> Result<()>;
}

/// The supervisor goals the panel lists (plan todo 16).
#[async_trait]
pub trait WorkSource: Send + Sync {
    /// Every goal that is not completed or cancelled, plus the goals that became completed or
    /// cancelled at or after `since_ms`; most recently updated first.
    async fn list(&self, since_ms: i64) -> Result<Vec<WorkItem>>;
}

/// Persisted standing rules (task 2).
#[async_trait]
pub trait RuleStore: Send + Sync {
    async fn list(&self) -> Result<Vec<StandingRule>>;
    /// Inserts (`id == 0`) or replaces a rule; returns the stored rule.
    async fn upsert(&self, rule: StandingRule) -> Result<StandingRule>;
}

/// What the typed agent-event stream says about one session this pass. Screen text never
/// enters it: a session without typed provenance is never classified at all (observe-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TypedReading {
    /// A typed fault (the agent's own error/quota/rate-limit report, carried in
    /// [`FleetSession::health`]) that is news: its event arrived after the session's baseline.
    pub fresh_fault: bool,
    /// Since when the hub has seen the session's turn run without an agent report or any output:
    /// the quiet clock a stall is judged on. `None` before the first typed event.
    pub quiet_since_ms: Option<i64>,
}

/// Pure session health classification (task 3) from typed agent events only.
pub trait HealthClassifier: Send + Sync {
    fn classify(
        &self,
        session: &FleetSession,
        typed: &TypedReading,
        rules: &[StandingRule],
        now_ms: i64,
    ) -> HealthKind;
}

/// Direct control of sessions over agent control (tasks 4, 6, 9).
#[async_trait]
pub trait SessionControl: Send + Sync {
    /// Interrupts the running turn (Ctrl-C). Never goes through the engine.
    async fn stop(&self, session: &SessionRef) -> Result<()>;
    /// Types `text` into the session and submits it.
    async fn send(&self, session: &SessionRef, text: &str) -> Result<()>;
    /// Answers a pending prompt; fails when `screen_revision` is stale. On success returns the
    /// request id of the delivery receipt the host accepted it under, when the host returned one.
    async fn answer(
        &self,
        session: &SessionRef,
        prompt_id: &str,
        screen_revision: Option<&str>,
        option_index: usize,
    ) -> Result<Option<String>>;
    /// Last `lines` lines of the terminal.
    async fn read_tail(&self, session: &SessionRef, lines: usize) -> Result<String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_ref_round_trips() {
        let made = SessionRef::new("host-1", "abc:123");
        assert_eq!(made.as_str(), "host-1:abc:123");
        let parsed = SessionRef::parse(made.as_str()).unwrap();
        assert_eq!(parsed, made);
        assert_eq!(parsed.host_id(), "host-1");
        assert_eq!(parsed.backend_session_id(), "abc:123");
        assert_eq!(parsed.to_string(), "host-1:abc:123");
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            json!("host-1:abc:123")
        );
        assert!(SessionRef::parse("nohost").is_err());
        assert!(SessionRef::parse(":x").is_err());
        assert!(SessionRef::parse("x:").is_err());
    }

    #[test]
    fn a_paired_computers_url_host_id_is_one_host_id() {
        let host = "http://127.0.0.1:8443/host/a%3Ab";
        let made = SessionRef::new(host, "abc:123");
        let parsed = SessionRef::parse(made.as_str()).unwrap();
        assert_eq!(parsed.host_id(), host);
        assert_eq!(parsed.backend_session_id(), "abc:123");
        assert!(SessionRef::parse("https://relay.example/host/m:").is_err());
        assert!(SessionRef::parse("https://relay.example/no-host-segment:s").is_err());
    }

    fn fleet_session() -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("mac", "s1"),
            host_id: "mac".into(),
            host_label: "This Mac".into(),
            title: "Fix relay reconnect".into(),
            cwd: "/work/ferryx".into(),
            agent: "claude".into(),
            state: "blocked".into(),
            state_source: "provider".into(),
            screen_readable: true,
            event_sequence: None,
            fault_id: None,
            fault_at_ms: None,
            agent_reported_at_ms: None,
            output_at_ms: None,
            screen_working: None,
            state_since_ms: Some(1_000),
            screen_changed_at_ms: None,
            pending_prompt: Some(PendingPrompt {
                prompt_id: "p1".into(),
                kind: "approval".into(),
                question: "Run the migration?".into(),
                command: None,
                options: vec!["Allow".into(), "Deny".into()],
                screen_revision: Some("r7".into()),
                origin: PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
            }),
            last_assistant_line: None,
            updated_at_ms: 2_000,
            stale: false,
            health: None,
            attention: None,
            reason: None,
            branch: None,
            episode_id: None,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            outcome: None,
            workspace_id: None,
            settled_at_ms: None,
            snooze_until_ms: None,
            triage_revision: None,
            last_action: None,
            summary_text: None,
            summary_updated_at_ms: None,
            summary_stale: None,
            account_id: None,
            account_label: None,
            host_resource_ref: None,
            delivery_state: None,
            draft_held: None,
            unsupervised: None,
        }
    }

    #[test]
    fn fleet_session_json_is_camel_case() {
        let value = serde_json::to_value(fleet_session()).unwrap();
        assert_eq!(
            value,
            json!({
                "sessionRef": "mac:s1",
                "hostId": "mac",
                "hostLabel": "This Mac",
                "title": "Fix relay reconnect",
                "cwd": "/work/ferryx",
                "agent": "claude",
                "state": "blocked",
                "stateSource": "provider",
                "screenReadable": true,
                "stateSinceMs": 1000,
                "screenChangedAtMs": null,
                "pendingPrompt": {
                    "promptId": "p1",
                    "kind": "approval",
                    "question": "Run the migration?",
                    "command": null,
                    "options": ["Allow", "Deny"],
                    "screenRevision": "r7",
                    "origin": "screen",
                    "blocking": false
                },
                "lastAssistantLine": null,
                "updatedAtMs": 2000,
                "stale": false
            })
        );
        let back: FleetSession = serde_json::from_value(value).unwrap();
        assert_eq!(back, fleet_session());
    }

    #[test]
    fn legacy_fleet_session_defaults_episode_metadata_to_none() {
        let session: FleetSession = serde_json::from_value(json!({
            "sessionRef": "mac:s1", "hostId": "mac", "hostLabel": "Mac",
            "title": "task", "cwd": "/work", "agent": "claude", "state": "idle",
            "stateSource": "provider", "updatedAtMs": 1, "stale": false
        }))
        .unwrap();
        assert_eq!(session.episode_id, None);
        assert_eq!(session.completed_at_ms, None);
        assert_eq!(session.last_seen_at_ms, None);
        assert_eq!(session.lease_expires_at_ms, None);
        assert_eq!(session.outcome, None);
        assert_eq!(session.workspace_id, None);
        let value = serde_json::to_value(&session).unwrap();
        for key in [
            "settledAtMs",
            "snoozeUntilMs",
            "triageRevision",
            "lastAction",
            "summaryText",
            "summaryUpdatedAtMs",
            "summaryStale",
            "accountId",
            "accountLabel",
            "hostResourceRef",
            "deliveryState",
            "draftHeld",
        ] {
            assert!(value.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn fleet_session_episode_metadata_round_trips_in_camel_case() {
        for outcome in ["done", "error"] {
            let mut session = fleet_session();
            session.episode_id = Some("episode-1".into());
            session.completed_at_ms = Some(3_000);
            session.last_seen_at_ms = Some(4_000);
            session.lease_expires_at_ms = Some(5_000);
            session.outcome = Some(outcome.into());
            session.workspace_id = Some("workspace-1".into());
            let value = serde_json::to_value(&session).unwrap();
            assert_eq!(value["episodeId"], json!("episode-1"));
            assert_eq!(value["completedAtMs"], json!(3_000));
            assert_eq!(value["lastSeenAtMs"], json!(4_000));
            assert_eq!(value["leaseExpiresAtMs"], json!(5_000));
            assert_eq!(value["outcome"], json!(outcome));
            assert_eq!(value["workspaceId"], json!("workspace-1"));
            assert_eq!(
                serde_json::from_value::<FleetSession>(value).unwrap(),
                session
            );
        }
    }

    #[test]
    fn action_entry_json_is_camel_case() {
        let entry = ActionEntry {
            id: 3,
            incident_key: "proxy-502".into(),
            session_ref: Some(SessionRef::new("win", "s9")),
            kind: ActionKind::RuleChanged,
            summary: "Retried".into(),
            basis: "default rule".into(),
            evidence: vec![EvidenceRef {
                kind: "receipt".into(),
                id: "r1".into(),
            }],
            undo: Some(UndoHandle {
                kind: "restoreRule".into(),
                payload: json!({ "ruleId": 1 }),
            }),
            live: true,
            created_at_ms: 10,
            updated_at_ms: 20,
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            value,
            json!({
                "id": 3,
                "incidentKey": "proxy-502",
                "sessionRef": "win:s9",
                "kind": "ruleChanged",
                "summary": "Retried",
                "basis": "default rule",
                "evidence": [{ "kind": "receipt", "id": "r1" }],
                "undo": { "kind": "restoreRule", "payload": { "ruleId": 1 } },
                "live": true,
                "createdAtMs": 10,
                "updatedAtMs": 20
            })
        );
        assert_eq!(serde_json::from_value::<ActionEntry>(value).unwrap(), entry);
    }

    #[test]
    fn tagged_enums_use_camel_case_fields() {
        assert_eq!(
            serde_json::to_value(HealthKind::Quota {
                reset_at_ms: Some(5)
            })
            .unwrap(),
            json!({ "type": "quota", "resetAtMs": 5 })
        );
        assert_eq!(
            serde_json::to_value(HealthKind::Healthy).unwrap(),
            json!({ "type": "healthy" })
        );
        assert_eq!(
            serde_json::to_value(AnswerDecision::Escalate {
                recommended_index: 0,
                reason: "why".into()
            })
            .unwrap(),
            json!({ "type": "escalate", "recommendedIndex": 0, "reason": "why" })
        );
    }

    #[test]
    fn default_rules_match_the_plan() {
        let rules = default_rules();
        let find = |kind: RuleKind| rules.iter().find(|r| r.kind == kind).unwrap();
        assert_eq!(rules.len(), 4);
        assert_eq!(
            find(RuleKind::UpstreamRetry).params,
            json!({ "backoffSecs": [60, 120, 300, 600], "thenEverySecs": 600 })
        );
        assert_eq!(
            find(RuleKind::StallRestart).params,
            json!({ "thresholdSecs": 300, "maxRestarts": 1 })
        );
        assert_eq!(
            find(RuleKind::QuotaResume).params,
            json!({ "fallbackSecs": 600, "nextAccount": false })
        );
        assert_eq!(
            find(RuleKind::AskBeforeIrreversible).params,
            json!({ "enabled": true })
        );
        assert!(rules.iter().all(|r| r.scope == RuleScope::default()));
    }

    /// Every combination of the axes, judged by a table written independently of the rules'
    /// code shape.
    #[test]
    fn attention_group_matches_an_independent_expectation_for_all_144_combinations() {
        use AttentionActivity as A;
        use AttentionCompletion as C;
        use AttentionDemand as D;
        use AttentionGroup as G;
        use AttentionOwnership as O;
        use AttentionRead as R;
        fn expected(d: D, a: A, c: C, r: R, o: O) -> G {
            match (o, d, r, a, c) {
                (O::Supervisor, _, _, A::Working, _) => G::Working,
                (O::Supervisor, _, _, A::Stopped | A::Unknown, _) => G::Seen,
                (_, D::Question | D::Approval | D::Error, R::Unread, _, _) => G::NeedsYou,
                (_, D::Question | D::Approval | D::Error, R::Read, _, _) => G::Seen,
                (_, D::None, _, A::Working, _) => G::Working,
                (_, D::None, R::Unread, A::Stopped | A::Unknown, C::Reported) => G::Unread,
                (_, D::None, _, A::Stopped | A::Unknown, _) => G::Seen,
            }
        }
        let mut count = 0;
        let mut groups = std::collections::HashSet::new();
        for d in [D::None, D::Question, D::Approval, D::Error] {
            for a in [A::Working, A::Stopped, A::Unknown] {
                for c in [C::Reported, C::None] {
                    for r in [R::Read, R::Unread] {
                        for o in [O::Owner, O::Delegated, O::Supervisor] {
                            let axes = AttentionAxes {
                                demand: d,
                                activity: a,
                                completion: c,
                                read: r,
                                ownership: o,
                            };
                            let group = attention_group(&axes);
                            assert_eq!(group, expected(d, a, c, r, o), "{axes:?}");
                            groups.insert(group);
                            count += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(count, 144);
        assert_eq!(groups.len(), 4, "every group is reachable");
    }

    #[test]
    fn attention_travels_in_camel_case() {
        let attention = Attention::of(AttentionAxes {
            demand: AttentionDemand::Approval,
            activity: AttentionActivity::Stopped,
            completion: AttentionCompletion::None,
            read: AttentionRead::Unread,
            ownership: AttentionOwnership::Owner,
        });
        let value = serde_json::to_value(attention).unwrap();
        assert_eq!(
            value,
            json!({
                "axes": {
                    "demand": "approval", "activity": "stopped", "completion": "none",
                    "read": "unread", "ownership": "owner"
                },
                "group": "needsYou"
            })
        );
        assert_eq!(
            serde_json::from_value::<Attention>(value).unwrap(),
            attention
        );
    }

    #[test]
    fn effective_attention_group_matches_all_576_triage_combinations() {
        let mut count = 0;
        for demand in [
            AttentionDemand::None,
            AttentionDemand::Question,
            AttentionDemand::Approval,
            AttentionDemand::Error,
        ] {
            for activity in [
                AttentionActivity::Working,
                AttentionActivity::Stopped,
                AttentionActivity::Unknown,
            ] {
                for completion in [AttentionCompletion::Reported, AttentionCompletion::None] {
                    for read in [AttentionRead::Read, AttentionRead::Unread] {
                        for ownership in [
                            AttentionOwnership::Owner,
                            AttentionOwnership::Delegated,
                            AttentionOwnership::Supervisor,
                        ] {
                            let axes = AttentionAxes {
                                demand,
                                activity,
                                completion,
                                read,
                                ownership,
                            };
                            for settled in [false, true] {
                                for snoozed in [false, true] {
                                    let expected = match (
                                        demand,
                                        ownership,
                                        activity,
                                        completion,
                                        read,
                                        settled || snoozed,
                                    ) {
                                        (
                                            AttentionDemand::Question
                                            | AttentionDemand::Approval
                                            | AttentionDemand::Error,
                                            _,
                                            _,
                                            _,
                                            _,
                                            _,
                                        ) => AttentionGroup::NeedsYou,
                                        (
                                            _,
                                            AttentionOwnership::Supervisor,
                                            AttentionActivity::Stopped | AttentionActivity::Unknown,
                                            _,
                                            _,
                                            _,
                                        ) => AttentionGroup::Seen,
                                        (_, _, AttentionActivity::Working, _, _, _) => {
                                            AttentionGroup::Working
                                        }
                                        (
                                            _,
                                            _,
                                            _,
                                            AttentionCompletion::Reported,
                                            AttentionRead::Unread,
                                            false,
                                        ) => AttentionGroup::Unread,
                                        _ => AttentionGroup::Seen,
                                    };
                                    assert_eq!(
                                        effective_attention_group(&axes, settled, snoozed),
                                        expected,
                                        "{axes:?}, {settled}, {snoozed}"
                                    );
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(count, 576);
    }

    #[test]
    fn inbox_asks_only_need_attention_when_blocking() {
        let mut prompt = fleet_session().pending_prompt.unwrap();
        prompt.origin = PromptOrigin::InboxAsk;
        for blocking in [false, true] {
            prompt.blocking = blocking;
            let axes = AttentionAxes {
                demand: if prompt.blocking {
                    AttentionDemand::Question
                } else {
                    AttentionDemand::None
                },
                activity: AttentionActivity::Stopped,
                completion: AttentionCompletion::Reported,
                read: AttentionRead::Unread,
                ownership: AttentionOwnership::Owner,
            };
            assert_eq!(
                effective_attention_group(&axes, false, false),
                if blocking {
                    AttentionGroup::NeedsYou
                } else {
                    AttentionGroup::Unread
                }
            );
        }
    }

    #[test]
    fn legacy_prompt_defaults_and_secret_metadata_rejects_plaintext() {
        let prompt: PendingPrompt = serde_json::from_value(json!({
            "promptId": "p1", "kind": "question", "question": "Continue?", "options": []
        }))
        .unwrap();
        assert_eq!(prompt.origin, PromptOrigin::Screen);
        assert!(!prompt.blocking);
        assert_eq!(prompt.replace_key, None);
        assert_eq!(prompt.secret_meta, None);
        for (origin, wire) in [
            (PromptOrigin::Screen, "screen"),
            (PromptOrigin::Hook, "hook"),
            (PromptOrigin::Osc, "osc"),
            (PromptOrigin::WorkerBlocked, "workerBlocked"),
            (PromptOrigin::InboxAsk, "inboxAsk"),
            (PromptOrigin::InboxSecret, "inboxSecret"),
        ] {
            assert_eq!(serde_json::to_value(origin).unwrap(), json!(wire));
        }
        let metadata = json!({ "name": "token", "ephemeralPubkeyB64": "public-a", "machineAttachPubkeyB64": "public-b" });
        let parsed: SecretPromptMeta = serde_json::from_value(metadata.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), metadata);
        for field in ["value", "plaintext", "secret"] {
            let mut invalid = metadata.clone();
            invalid[field] = json!("forbidden");
            assert!(serde_json::from_value::<SecretPromptMeta>(invalid).is_err());
        }
    }

    #[test]
    fn fleet_session_extensions_round_trip_in_camel_case() {
        let mut value = serde_json::to_value(fleet_session()).unwrap();
        let extensions = json!({
            "settledAtMs": 10, "snoozeUntilMs": 20, "triageRevision": 3,
            "lastAction": "answered", "summaryText": "Ready", "summaryUpdatedAtMs": 30,
            "summaryStale": false, "accountId": "a1", "accountLabel": "Work",
            "hostResourceRef": "resource-1", "deliveryState": "delivered", "draftHeld": true
        });
        for (key, field) in extensions.as_object().unwrap() {
            value[key] = field.clone();
        }
        value["pendingPrompt"]["origin"] = json!("inboxSecret");
        value["pendingPrompt"]["replaceKey"] = json!("token-1");
        value["pendingPrompt"]["blocking"] = json!(true);
        value["pendingPrompt"]["secretMeta"] = json!({
            "name": "token", "ephemeralPubkeyB64": "public-a", "machineAttachPubkeyB64": "public-b"
        });
        let parsed: FleetSession = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    }

    #[test]
    fn session_triage_undo_round_trips_in_camel_case() {
        let data = SessionTriageUndo {
            session_id: "mac:s1".into(),
            expected_episode: "episode-1".into(),
            expected_revision: 2,
            previous_settled_at_ms: None,
            previous_snooze_until_ms: Some(30),
        };
        let handle = UndoHandle::session_triage(&data);
        let value = serde_json::to_value(&handle).unwrap();
        assert_eq!(
            value,
            json!({ "kind": "sessionTriage", "payload": {
                "sessionId": "mac:s1", "expectedEpisode": "episode-1", "expectedRevision": 2,
                "previousSettledAtMs": null, "previousSnoozeUntilMs": 30
            }})
        );
        assert_eq!(serde_json::from_value::<UndoHandle>(value).unwrap(), handle);
        assert_eq!(handle.as_session_triage(), Some(data));
        assert_eq!(
            UndoHandle {
                kind: "restoreRule".into(),
                payload: handle.payload.clone(),
            }
            .as_session_triage(),
            None
        );
        assert_eq!(
            UndoHandle {
                kind: SESSION_TRIAGE_UNDO_KIND.into(),
                payload: json!({}),
            }
            .as_session_triage(),
            None
        );
    }

    #[test]
    fn resume_text_known_agents_only() {
        for agent in [
            "claude",
            "claude-code",
            "codex",
            "mhc",
            "maho",
            "omo",
            "omp",
        ] {
            assert_eq!(resume_text(agent), Some("continue"), "{agent}");
        }
        assert_eq!(resume_text("bash"), None);
    }

    /// Drives `attention_group` and `effective_attention_group` through one session's life.
    /// With `FERRYX_TRACE_OUT_DIR` set it writes the judgments for
    /// `specs/AttentionGroupTrace.tla`, plus one mutated copy per invariant, named after the
    /// invariant the trace spec must report.
    #[test]
    fn trace_export_attention_group() {
        // demand activity completion read ownership episode settled snoozed group effective
        let steps = [
            "none stopped none read owner 1 false false seen seen",
            "none working none read owner 1 false false working working",
            // A completion opens episode 2, unread; triage settles only the effective group.
            "none stopped reported unread owner 2 false false unread unread",
            // A new turn keeps the reported completion until the next episode: still working.
            "none working reported unread owner 2 false false working working",
            "none stopped reported unread owner 2 false false unread unread",
            "none stopped reported unread owner 2 false true unread seen",
            "none stopped reported unread owner 2 true false unread seen",
            "none stopped reported read owner 2 true false seen seen",
            // A question opens episode 3; triage never hides a demand.
            "question stopped reported unread owner 3 false false needsYou needsYou",
            "question stopped reported unread owner 3 true true needsYou needsYou",
            // The supervisor takes the session over, then hands it back.
            "question stopped reported unread supervisor 3 false false seen needsYou",
            "question working reported unread supervisor 3 false false working needsYou",
            "question stopped reported unread owner 3 false false needsYou needsYou",
            // Read leaves needsYou; the open demand still wakes the effective group.
            "question stopped reported read owner 3 false false seen needsYou",
            // Answered: the delegated pane works again.
            "none working none read delegated 3 false false working working",
            // An approval opens episode 4 and is answered.
            "approval unknown none unread delegated 4 false false needsYou needsYou",
            "none unknown none unread delegated 4 false false seen seen",
            // The agent died mid-turn: an error demand opens episode 5.
            "error stopped reported unread owner 5 false true needsYou needsYou",
        ];
        let word = |value: &str| serde_json::Value::String(value.to_owned());
        let mut lines = Vec::new();
        for (index, step) in steps.iter().enumerate() {
            let fields: Vec<&str> = step.split_whitespace().collect();
            let axes = AttentionAxes {
                demand: serde_json::from_value(word(fields[0])).unwrap(),
                activity: serde_json::from_value(word(fields[1])).unwrap(),
                completion: serde_json::from_value(word(fields[2])).unwrap(),
                read: serde_json::from_value(word(fields[3])).unwrap(),
                ownership: serde_json::from_value(word(fields[4])).unwrap(),
            };
            let episode: u64 = fields[5].parse().unwrap();
            let (settled, snoozed) = (fields[6] == "true", fields[7] == "true");
            let group = attention_group(&axes);
            let effective = effective_attention_group(&axes, settled, snoozed);
            assert_eq!(json!(group), word(fields[8]), "{step}");
            assert_eq!(json!(effective), word(fields[9]), "{step}");
            lines.push(json!({
                "step": index + 1, "kind": "daemon",
                "demand": axes.demand, "activity": axes.activity, "completion": axes.completion,
                "read": axes.read, "ownership": axes.ownership, "episode": episode,
                "settled": settled, "snoozed": snoozed, "group": group, "effective": effective
            }));
        }
        let Some(dir) = std::env::var_os("FERRYX_TRACE_OUT_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, lines: &[serde_json::Value]| {
            let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(dir.join(name), body).unwrap();
        };
        write("attention_group.rust.valid.ndjson", &lines);
        let mutants = [
            ("SupervisorOwnedNeverNeedsYou", 10, "group", "needsYou"),
            ("DemandWakes", 13, "effective", "seen"),
            ("TriageHidesOnlyUnread", 5, "effective", "unread"),
            ("RunningTurnIsWorking", 3, "group", "unread"),
            ("NeedsYouLeavesOnlyByResolution", 9, "group", "seen"),
            ("JudgmentsMatchModel", 7, "read", "unread"),
        ];
        for (invariant, index, field, value) in mutants {
            let mut negative = lines.clone();
            negative[index][field] = json!(value);
            write(
                &format!("attention_group.rust.negative.{invariant}.ndjson"),
                &negative,
            );
        }
    }
}
