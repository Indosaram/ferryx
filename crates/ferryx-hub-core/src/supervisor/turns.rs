//! The live owner-conversation turns of a hub generation and what each did.
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use ferryx_hub_proto::supervisor::OperationClass;
use serde::Serialize;

use super::panel_contract::SessionRef;
use super::scope::ConversationScope;
use super::{AdmissionReceipt, ChannelProvider, ExecutionKind, RunState};
use crate::goals::types::GoalMode;
use crate::outbound_redact::redact;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkToolRejection {
    pub code: String,
    pub message: String,
}

impl WorkToolRejection {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: redact(message),
        }
    }
}

/// Choices the owner made explicitly in the adapter (a picker, a button, a flag) for this one
/// request. They are the only way to widen a grant beyond the baseline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnerChoices {
    pub project_id: Option<String>,
    pub host_id: Option<String>,
    pub kind: Option<ExecutionKind>,
    pub cwd: Option<String>,
    pub turn_limit: Option<u32>,
    pub operations: Vec<OperationClass>,
    /// An existing terminal pane on `host_id` to deliver the work to, instead of launching
    /// one. Only the owner's authenticated adapter sets it (`ferryx-cli supervisor submit
    /// --session`); the model's [`ferryx_hub_proto::supervisor::SubmitWork`] has no such field, and a sender who is not the
    /// owner is refused before it is read. Requires `host_id`.
    pub session_id: Option<String>,
}

/// Who sent a request and what they wrote, as the authenticated adapter established it. Never
/// built from model arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorContext {
    /// The verified sender, e.g. `slack:T1:U123`.
    pub principal: String,
    pub source_adapter: ChannelProvider,
    pub source_message_id: String,
    /// The original message exactly as authored.
    pub source_body: String,
    /// The owner-authored root of the thread this message replies in, when it is not this
    /// message. Context for the worker only: the dedupe id and body hash stay `source_body`'s.
    pub original_body: Option<String>,
    pub channel_binding_id: Option<String>,
    pub choices: OwnerChoices,
}

/// A persisted goal as admission reports it, read back after commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmittedWork {
    pub receipt: AdmissionReceipt,
    /// True when this source message was admitted before; nothing new was written.
    pub duplicate: bool,
    pub run_state: RunState,
    pub state_detail: Option<String>,
    /// Current goal revision (the receipt carries the admitted one).
    pub revision: i64,
    pub mode: GoalMode,
    pub turn_limit: u32,
    pub turns_remaining: u32,
    /// The operations the goal was granted, read back from the persisted goal (also on a
    /// replay).
    pub grant: Vec<OperationClass>,
    /// Generated from the persisted rows, never from model text.
    pub acknowledgment: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SubmitOutcome {
    /// Persisted and `ready`: the daemon dispatcher starts its first turn.
    Admitted(Box<AdmittedWork>),
    /// Persisted on hold: its scope needs the owner, and nothing is sent to a worker.
    AwaitingOwner(Box<AdmittedWork>),
    /// Not work. Nothing was persisted.
    Conversational { reason: String },
    /// The owner has to pick a project, host or worker kind first. Nothing was persisted.
    NeedsChoice { missing: String, detail: String },
}

/// The goals a turn's outcomes registered.
pub fn admitted_goals(outcomes: &[SubmitOutcome]) -> Vec<String> {
    outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            SubmitOutcome::Admitted(work) | SubmitOutcome::AwaitingOwner(work) => {
                Some(work.receipt.goal_id.clone())
            }
            _ => None,
        })
        .collect()
}

/// An owner conversation the hub authenticates itself: its scope and how admission names the
/// source of a turn's work. The app and the hub's own events ([`super::system_work`]) share one
/// handler path ([`AppWorkTools`]); only the channel differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerChannel {
    /// A fixed key (`app`, `system`) or one per chat (`telegram:<chat id>`).
    pub channel_key: std::borrow::Cow<'static, str>,
    pub adapter: ChannelProvider,
    /// The turn text is the owner's own words: it may hand over, pause or resume a session and
    /// answer a project question. Hub event text is not, so it never does any of that, and
    /// (owner 2026-12-09) its turn only reads and reports status ([`hub_event_tool`]): it never
    /// types into, answers or stops a pane, and the work it submits waits for the owner.
    pub owner_authored: bool,
}

impl OwnerChannel {
    /// The conversation scope of every turn of this channel: no project, its channel key.
    pub fn scope(&self) -> ConversationScope {
        ConversationScope {
            project_id: None,
            channel_key: self.channel_key.clone().into_owned(),
        }
    }

    /// The `channel_id` a question this channel asks is recorded under: the chat after the
    /// channel's prefix (`telegram:<chat id>` records `<chat id>`), or the fixed key (`app`).
    pub fn question_channel_id(&self) -> &str {
        self.channel_key
            .split_once(':')
            .map_or(self.channel_key.as_ref(), |(_, chat)| chat)
    }

    /// The actor of one turn: the installation's `owner`, never the model, with the turn's
    /// text as the source body and `<channel>:<request_id>` as its admission source id.
    pub fn actor(&self, owner: &str, request_id: &str, body: &str) -> ActorContext {
        ActorContext {
            principal: owner.to_owned(),
            source_adapter: self.adapter,
            source_message_id: format!("{}:{request_id}", self.channel_key),
            source_body: body.to_owned(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        }
    }
}

/// Who sent the message a turn answers, as the adapter that received it authenticated them.
/// Never taken from model arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requester {
    /// A person, by the principal the adapter verified (`slack:T1:U123`, `desktop:owner`).
    Person(String),
    /// Text a webhook delivered, by its source: it orders nothing.
    Webhook(String),
}

impl Requester {
    pub fn principal(&self) -> &str {
        match self {
            Self::Person(principal) | Self::Webhook(principal) => principal,
        }
    }

    /// How the hub database names the kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Person(_) => "person",
            Self::Webhook(_) => "webhook",
        }
    }

    /// Whether this is the person `principal`.
    pub fn is(&self, principal: &str) -> bool {
        matches!(self, Self::Person(person) if person == principal)
    }
}

/// A turn in flight: its channel, the message, the sessions it addressed and what its submits
/// did.
pub struct AppTurn {
    pub channel: OwnerChannel,
    /// The chat's channel binding, when the channel has one (a Telegram chat): admission reads
    /// the bound project from it and a goal report goes back to that chat.
    pub binding_id: Option<String>,
    pub request_id: String,
    pub text: String,
    /// The question its client or its reply points at.
    pub reference: Option<Reference>,
    pub mentions: Vec<SessionRef>,
    /// What the turn's work tools did so far.
    pub record: TurnRecord,
    pub origin: TurnOrigin,
    /// The message's sender, when the router named one (a pane session's turn). `None` for the
    /// turns whose channel decides who speaks: the owner's own conversations and hub events.
    pub requester: Option<Requester>,
}

#[derive(Default)]
pub struct Registry {
    pub next: u64,
    pub live: HashMap<u64, AppTurn>,
}

/// The live owner-conversation turns of one hub generation (its [`SupervisorRuntime`]). A turn
/// token carries the generation's runtime id in its high 32 bits, so a token another generation
/// issued names no turn here, whatever its sequence number: the work tools of a later generation
/// refuse it.
pub struct TurnRegistry {
    pub runtime: u64,
    turns: Mutex<Registry>,
}

/// How an owner message points at one question besides its words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    /// The client sent the question's id.
    Question(String),
    /// The message replies to this message, or is in the thread below it.
    Message(String),
}

/// What one owner turn did through the typed work tools. The reply is rendered from this
/// record, never from the model's wording alone ([`crate::chat::owner_reply::render_reply`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnRecord {
    /// Outcomes of the submits admission answered (persisted or not).
    pub outcomes: Vec<SubmitOutcome>,
    /// Codes of submit attempts admission refused or failed; nothing was persisted for them.
    pub rejected: Vec<String>,
    /// The turn read an existing goal of this owner through the Status tool.
    pub status_used: bool,
    /// Goals this turn's follow-up corrected, with the revision each correction made: the
    /// owner's message reached work that already runs, so nothing new was registered and
    /// nothing has to be.
    pub corrected: Vec<(String, i64)>,
    /// The reply names an existing goal of this owner.
    pub cites_owned_goal: bool,
    /// A goal the reply names or the thread is bound to is held `degraded`, so it is not
    /// running ([`stalled_goal`]).
    pub stalled: Option<StalledGoal>,
    /// Choices this turn made for the owner from the model's recommendation, one line each, so
    /// the reply names them and the owner can redirect the work.
    pub picked: Vec<String>,
    /// The turn's model acted on the message (a correction, an answer to a session), so the hub
    /// does not read an answer to an open question into it afterwards.
    pub acted: bool,
    /// The turn stored a backlog item.
    pub queued: bool,
}

impl TurnRecord {
    pub fn submit_attempted(&self) -> bool {
        !self.outcomes.is_empty() || !self.rejected.is_empty()
    }
}

/// A goal of this owner held `degraded`, as the reply has to report it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalledGoal {
    /// The goal's `state_detail`, its failure code first.
    pub detail: String,
    pub retry: RetryStatus,
}

impl StalledGoal {
    pub fn note(&self) -> String {
        let retry = match self.retry {
            RetryStatus::Automatic => "It will retry automatically",
            RetryStatus::UsedUp => "Retries are used up; tell me to retry or correct it",
            RetryStatus::OwnerOnly => "It will not retry by itself; tell me to retry or correct it",
        };
        format!("This work is not running: {}. {retry}.", self.detail)
    }
}

/// Whether a degraded goal comes back by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryStatus {
    /// A configuration launch failure with automatic retries left.
    Automatic,
    /// A configuration launch failure that used all [`crate::supervisor::AUTO_RETRY_LIMIT`]
    /// retries.
    UsedUp,
    /// Any other failure: only the owner brings it back.
    OwnerOnly,
}

/// What a chat adapter authenticated about a turn's message beyond its channel: where in the
/// chat it is (a thread), and what its binding chose. Empty for a chat with no such identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnOrigin {
    /// The adapter's authenticated owner, when it is not the installation's.
    pub principal: Option<String>,
    /// The admission source id, when it is not `<channel>:<request id>`.
    pub source_message_id: Option<String>,
    /// The owner's own words of the thread root a reply was enriched with.
    pub original_body: Option<String>,
    /// The project the conversation's binding names; also the project of its scope.
    pub project_id: Option<String>,
    /// The chat and thread of a threaded conversation: its goals name the project, its questions
    /// are asked in it, and `conversation_id` finds them.
    pub thread: Option<(String, String)>,
    pub conversation_id: Option<String>,
}

impl TurnRegistry {
    pub fn origin(&self, turn: Option<u64>) -> TurnOrigin {
        turn.and_then(|token| self.lock().live.get(&token).map(|live| live.origin.clone()))
            .unwrap_or_default()
    }

    /// The sender of the live turn `turn`'s message, when its router named one.
    pub fn requester(&self, turn: Option<u64>) -> Option<Requester> {
        self.lock().live.get(&turn?)?.requester.clone()
    }

    /// The message text of the live turn `turn`.
    pub fn text(&self, turn: Option<u64>) -> Option<String> {
        self.lock().live.get(&turn?).map(|live| live.text.clone())
    }

    /// Changes the record of the live turn `turn`.
    pub fn update(&self, turn: Option<u64>, change: impl FnOnce(&mut TurnRecord)) {
        let Some(token) = turn else { return };
        if let Some(live) = self.lock().live.get_mut(&token) {
            change(&mut live.record);
        }
    }

    pub fn new(runtime: u64) -> Self {
        Self {
            runtime,
            turns: Mutex::new(Registry::default()),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Registry> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The question the message of the live turn `turn` points at besides its words.
    pub fn reference(&self, turn: Option<u64>) -> Option<Reference> {
        self.lock().live.get(&turn?)?.reference.clone()
    }

    /// The sessions the live turn `turn` addressed with @; none without such a turn.
    pub fn mentions(&self, turn: Option<u64>) -> Vec<SessionRef> {
        turn.and_then(|token| {
            self.lock()
                .live
                .get(&token)
                .map(|live| live.mentions.clone())
        })
        .unwrap_or_default()
    }

    /// The goals the turn registered so far.
    pub fn admitted(&self, turn: Option<u64>) -> Vec<String> {
        turn.and_then(|token| {
            self.lock()
                .live
                .get(&token)
                .map(|live| admitted_goals(&live.record.outcomes))
        })
        .unwrap_or_default()
    }

    /// Whether a submit of the live turn `token` ended on a question to the owner.
    pub fn asked(&self, token: u64) -> bool {
        self.lock().live.get(&token).is_some_and(|live| {
            let outcomes = &live.record.outcomes;
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, SubmitOutcome::NeedsChoice { .. }))
        })
    }

    /// The token of the one live turn, for a test whose turn is started by the code under test.
    #[cfg(any(test, feature = "test-support"))]
    pub fn only_live(&self) -> u64 {
        let turns = self.lock();
        let tokens: Vec<u64> = turns.live.keys().copied().collect();
        assert_eq!(tokens.len(), 1, "live turns");
        tokens[0]
    }

    /// Records that the model acted on the live turn `turn`'s message.
    pub fn mark_acted(&self, turn: Option<u64>) {
        self.update(turn, |record| record.acted = true);
    }

    /// Records one submit's outcome on the live turn `turn`.
    pub fn push_outcome(&self, turn: Option<u64>, outcome: &SubmitOutcome) {
        self.update(turn, |record| record.outcomes.push(outcome.clone()));
    }
}
