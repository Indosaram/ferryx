//! One route in and one route out for every message the supervisor's pane sessions are given
//! (plan todos 13 and 14).
//!
//! - **In.** Every surface (app, phone, CLI, messengers, webhooks, and the hub itself for lane
//!   events, assistant work and notices) calls [`Messages::submit`]. The message is stored under its
//!   request id first (`supervisor_messages`); the same id again answers with the stored message,
//!   and the same id with other text, sender or origin is refused. The router picks the session
//!   from the origin: private surfaces of the owner go to the default session (or an extra owner
//!   session he named), a shared channel to its own channel session, another person or a webhook
//!   source to its own person session.
//! - **Hand-over.** One message at a time per session, and only while no turn runs in it: the
//!   message is marked handed (with the exact text handed) before the daemon queue gets it, and
//!   typed once the daemon reports it typed, which opens its turn ([`PaneTools::open_turn`]).
//!   Internal messages wait while any owner message waits, never interrupt a turn, and those of
//!   one goal are handed over together. In a shared channel messages keep their arrival order.
//! - **Out.** The turn result is stored first, then posted to each origin once: a messenger origin
//!   through the chat outbox in the same transaction, an app origin through [`Messages::subscribe`]
//!   and [`Messages::message`]. Internal messages are never posted: the supervisor asks the owner
//!   through its question tools when a decision is his.
//! - **Steer and stop.** [`Messages::steer`] types a message into the running turn without
//!   interrupting it; the turn is then shared and each origin of it gets its reply once. Its
//!   sender's limits are checked like any message's. [`Messages::stop`] interrupts the turn,
//!   ends it as stopped, replaces the session's credential and reopens its question.
//! - **Restart.** [`Messages::reconcile`] reopens the turns the daemon still runs and settles the
//!   ones that ended; a handed message is asked about again by its request id and exact text, and
//!   one whose outcome cannot be known becomes `uncertain`: shown to its person, never rerun.
//! - **Rights.** A turn runs with its requester's rights. Before a turn of someone with more rights
//!   than the requester of the session's previous turn starts, the pane is restarted (continuing
//!   its conversation), so nothing an earlier, less privileged turn left running in the pane can
//!   act with the new turn's rights. A steered message joins a running turn only when its sender
//!   has the rights of that turn's requester; else it waits for the ordinary hand-over.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{broadcast, Notify};

use super::admission::{self, AdmissionError};
use super::held_work::{self, Admission};
use super::pane_context::{self, Compaction, PaneMessage};
use super::pane_host::{Handover, TurnOutcome};
use super::pane_session::{
    Demand, LivePane, NewSession, PaneSessions, SessionChoice, SessionError, SessionKind,
    SessionRow, DEFAULT_SESSION, SESSION_RETIRED, SESSION_STOPPED,
};
use super::pane_tools::{OpenTurn, PaneTools, TurnEnd, PANE_TURN_OPEN, PANE_TURN_SEEN};
use super::panel_contract::SessionRef;
use super::questions::{self, TurnEnded};
use super::session_tools::FleetSource;
use super::turns::Requester;
use super::ChannelProvider;
use crate::chat::session::SessionKey;

/// A request id used again for another message.
pub const MESSAGE_CONFLICT: &str = "SUPERVISOR_MESSAGE_CONFLICT";
/// A message without a request id or text.
pub const MESSAGE_INVALID: &str = "SUPERVISOR_MESSAGE_INVALID";
/// A message, or a running turn, that does not exist.
pub const MESSAGE_UNKNOWN: &str = "SUPERVISOR_MESSAGE_UNKNOWN";
/// Stop asked by someone who is neither the owner nor the turn's requester.
pub const STOP_NOT_ALLOWED: &str = "SUPERVISOR_STOP_NOT_ALLOWED";
/// The hub store or a pane failed.
pub const MESSAGE_STORE: &str = "SUPERVISOR_MESSAGE_STORE";
/// [`Messages::ask`] gave up waiting; the message goes on and its result stays readable.
pub const MESSAGE_TIMEOUT: &str = "SUPERVISOR_MESSAGE_TIMEOUT";
/// A person's or webhook's message over [`MAX_TEXT_CHARS`]; its message is the refusal to show.
pub const MESSAGE_TOO_LONG: &str = "SUPERVISOR_MESSAGE_TOO_LONG";
/// A message a stop, usage limit or harness fence keeps from starting.
pub const MESSAGE_HELD: &str = "SUPERVISOR_MESSAGE_HELD";
/// The `detail` of a waiting message failed because the files it names stayed on the computer
/// the supervisor moved from. The app words it by this value.
pub const FILES_LEFT_BEHIND: &str = "its files stayed on the computer the supervisor moved from";
/// Most characters a message's text may have. The app's send-turn body leaves 4 MiB for the
/// prompt and main set no limit of its own, so this keeps a long pasted log or file (about 2 000
/// lines of 100 characters) passing while it still fits a pane agent's context with room left.
pub const MAX_TEXT_CHARS: usize = 200_000;

/// How often the hand-over loop looks at the open messages when nothing wakes it.
const TICK: Duration = Duration::from_secs(5);
/// The `owner_wait` marker of a message whose sender was told its session is stopped.
const STOPPED_TOLD: &str = "session-stopped";
/// A channel, person or webhook pane with no message for this long is closed; its next message
/// resumes its conversation.
pub const IDLE_PARK: Duration = Duration::from_secs(30 * 60);
/// A turn that shows no progress for this long is ended and its pane restarted, as origin/main's
/// core turn deadline did; a turn that keeps showing progress is never cut.
pub const TURN_DEADLINE: Duration = Duration::from_secs(30 * 60);
/// How long a stop waits for the pane to say what became of the interrupted turn.
const STOP_SETTLE_WAIT: Duration = Duration::from_secs(5);
/// How long one wait for a running turn lasts before the hand-over looks at its pane again, so a
/// question the agent opens meanwhile reaches its conversation within seconds (Q-1).
const PROMPT_LOOK: Duration = Duration::from_secs(3);
/// Results kept for a subscriber that falls behind.
const RESULT_BACKLOG: usize = 256;

/// Where a message came from, and so where its reply goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Origin {
    pub surface: ChannelProvider,
    pub place: Place,
    pub reply: Reply,
}

/// Whether a message came from a private conversation or a shared channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Place {
    Private,
    /// A shared channel, by an address stable across its messages (a messenger channel's session
    /// storage key without the user).
    Channel {
        address: String,
    },
}

/// Where the reply goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Reply {
    /// Posted to this messenger conversation through the chat outbox.
    Messenger { session: SessionKey },
    /// Read by the surface (app, phone, CLI) from [`Messages::subscribe`] or [`Messages::message`];
    /// `client` tells its posts apart (a device or chat thread id).
    App { client: String },
    /// Not posted anywhere (an internal question whose asker reads the answer itself).
    Silent,
    /// The answer to hub events (lane events, worker and job results, urgent events) addressed to
    /// the conversation `session`: reported there through the owner report gate with its
    /// grouping, quiet and urgent rules (`system_work::report`), `urgent` for the owner's
    /// direct messages. A turn that does not finish reports the events as received
    /// (`system_work::report_unhandled`).
    Report { session: SessionKey, urgent: bool },
}

impl Origin {
    /// The place a reply lands, comparable across messages.
    pub fn address(&self) -> String {
        match &self.reply {
            Reply::Messenger { session } => format!("messenger:{}", session.storage_key()),
            Reply::App { client } => format!("app:{}:{client}", self.surface),
            Reply::Silent => "silent".to_owned(),
            Reply::Report { session, .. } => format!("report:{}", session.storage_key()),
        }
    }
}

/// Who sent a message, as the surface knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SenderIn {
    /// A person, by the principal admission knows them by.
    Person(String),
    /// A webhook, by its source.
    Webhook(String),
    /// The hub itself: `source` names what (a lane event, the assistant, a notice); `goal`
    /// batches the messages of one goal.
    Internal {
        source: String,
        goal: Option<String>,
    },
}

/// Who sent a message, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "camelCase")]
pub enum Sender {
    Owner(String),
    Person(String),
    Webhook(String),
    Internal(String),
}

impl Sender {
    fn kind(&self) -> &'static str {
        match self {
            Self::Owner(_) => "owner",
            Self::Person(_) => "person",
            Self::Webhook(_) => "webhook",
            Self::Internal(_) => "internal",
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Owner(id) | Self::Person(id) | Self::Webhook(id) | Self::Internal(id) => id,
        }
    }

    fn parse(kind: &str, id: String) -> Self {
        match kind {
            "owner" => Self::Owner(id),
            "webhook" => Self::Webhook(id),
            "internal" => Self::Internal(id),
            _ => Self::Person(id),
        }
    }
}

/// Where a message stands. Finished, failed, uncertain and cancelled are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MessageState {
    Accepted,
    Handed,
    Typed,
    Finished,
    Failed,
    /// It may have run; it is shown to its person and never handed over again.
    Uncertain,
    Cancelled,
}

impl MessageState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Handed => "handed",
            Self::Typed => "typed",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Uncertain => "uncertain",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "handed" => Self::Handed,
            "typed" => Self::Typed,
            "finished" => Self::Finished,
            "failed" => Self::Failed,
            "uncertain" => Self::Uncertain,
            "cancelled" => Self::Cancelled,
            _ => Self::Accepted,
        }
    }

    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Finished | Self::Failed | Self::Uncertain | Self::Cancelled
        )
    }
}

/// One message a surface submits.
#[derive(Debug, Clone)]
pub struct Submission {
    /// The surface's id of the message; the same id again is the same message.
    pub request_id: String,
    pub sender: SenderIn,
    pub origin: Origin,
    pub text: String,
    /// An extra owner session the owner addressed; `None` is the default session. Ignored for
    /// anyone else and for shared channels.
    pub session: Option<String>,
    /// The folder a channel, person or webhook session is created in, from the channel's
    /// binding (never from message text); used only when this message creates the session.
    pub cwd: Option<String>,
    /// The title a channel or person session is created with: the channel's or person's name as
    /// the messenger shows it (`#general`, `Alice`). `None` names it by its messenger and id.
    /// Used only when this message creates the session.
    pub title: Option<String>,
}

/// A stored message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Accepted {
    pub request_id: String,
    pub session: String,
    pub state: MessageState,
    /// The request id was stored before: nothing new happened.
    pub repeated: bool,
    /// It was typed into the running turn of `joined`.
    pub joined: Option<String>,
}

/// A message as a surface reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub request_id: String,
    pub session: String,
    pub sender: Sender,
    pub origin: Origin,
    pub text: String,
    pub state: MessageState,
    pub joined: Option<String>,
    pub detail: Option<String>,
    /// Stop reached its turn and the turn has not ended yet: surfaces show "stopping".
    pub stopping: bool,
    pub result: Option<TurnOutcome>,
    /// The reply as its origin shows it, once the message settled.
    pub reply: Option<String>,
    pub accepted_at: String,
}

/// A settled message whose reply an app surface shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Delivery {
    pub request_id: String,
    pub session: String,
    pub origin: Origin,
    pub state: MessageState,
    pub reply: String,
    /// How long the turn ran, typed to settled; `None` when it never was typed.
    pub turn_ms: Option<u64>,
}

/// A message moved on (accepted, handed over, typed) or was edited away: what a surface shows
/// while it waits for the reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub request_id: String,
    pub session: String,
    pub origin: Origin,
    pub state: MessageState,
}

/// What [`Messages::subscribe`] yields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MessageEvent {
    Progress(Progress),
    /// A settled message whose reply an app surface shows.
    Delivered(Delivery),
}

/// Why a message was not taken or a turn not stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageError {
    pub code: String,
    pub message: String,
}

impl MessageError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for MessageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for MessageError {}

impl From<sqlx::Error> for MessageError {
    fn from(error: sqlx::Error) -> Self {
        Self::new(MESSAGE_STORE, error.to_string())
    }
}

impl From<SessionError> for MessageError {
    fn from(error: SessionError) -> Self {
        Self::new(&error.code, error.message)
    }
}

impl From<super::pane_host::PaneError> for MessageError {
    fn from(error: super::pane_host::PaneError) -> Self {
        Self::new(&error.code, error.message)
    }
}

impl From<crate::supervisor::work_call::WorkToolRejection> for MessageError {
    fn from(rejection: crate::supervisor::work_call::WorkToolRejection) -> Self {
        Self::new(&rejection.code, rejection.message)
    }
}

/// What a new session is created with.
#[derive(Debug, Clone)]
pub struct SessionDefaults {
    pub cwd: String,
    pub choice: SessionChoice,
}

/// Where a new message is stored.
struct Routed {
    session: String,
    origin: Origin,
}

/// What a restart found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Turns the daemon still runs, reopened.
    pub resumed: Vec<String>,
    /// Turns that ended while the hub was down, settled now.
    pub settled: Vec<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    request_id: String,
    session: String,
    sender_kind: String,
    sender: String,
    origin_json: String,
    origin_address: String,
    text: String,
    handed_text: Option<String>,
    run_as_kind: Option<String>,
    run_as: Option<String>,
    batch_key: Option<String>,
    state: String,
    joined: Option<String>,
    detail: Option<String>,
    result_json: Option<String>,
    owner_wait: Option<String>,
    accepted_at: String,
    /// Carries words someone else wrote ([`Messages::submit_quoted`]).
    quoted: bool,
    /// When Stop reached its running turn.
    stopping_at: Option<String>,
}

const COLUMNS: &str = "request_id, session, sender_kind, sender, origin_json, origin_address, \
    text, handed_text, run_as_kind, run_as, batch_key, state, joined, detail, result_json, owner_wait, accepted_at, quoted, stopping_at";

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

impl Row {
    /// Who the turn of this message runs for: its sender; for an internal message the owner (`None`
    /// while none is set), or the person or webhook an older build recorded as having ordered its
    /// goal, so a row stored before the upgrade never runs with more rights than it was given.
    fn requester(&self, owner: Option<&str>) -> Option<Requester> {
        match (self.sender(), self.run_as_kind.as_deref(), &self.run_as) {
            (Sender::Internal(_), Some("webhook"), Some(source)) => {
                Some(Requester::Webhook(source.clone()))
            }
            (Sender::Internal(_), Some(_), Some(principal)) => {
                Some(Requester::Person(principal.clone()))
            }
            (Sender::Internal(_), _, _) => owner.map(|owner| Requester::Person(owner.to_owned())),
            (Sender::Owner(principal) | Sender::Person(principal), _, _) => {
                Some(Requester::Person(principal))
            }
            (Sender::Webhook(source), _, _) => Some(Requester::Webhook(source)),
        }
    }

    fn sender(&self) -> Sender {
        Sender::parse(&self.sender_kind, self.sender.clone())
    }

    fn origin(&self) -> Result<Origin, MessageError> {
        serde_json::from_str(&self.origin_json).map_err(|error| {
            MessageError::new(
                MESSAGE_STORE,
                format!(
                    "message {} has an unreadable origin: {error}",
                    self.request_id
                ),
            )
        })
    }

    fn state(&self) -> MessageState {
        MessageState::parse(&self.state)
    }

    fn outcome(&self) -> Option<TurnOutcome> {
        self.result_json
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
    }
}

/// What [`Messages::answer_open_prompt`] did with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptReply {
    /// No prompt waits in its session's running turn.
    NoPrompt,
    /// It answered the open prompt and joined that turn.
    Answered,
    /// A prompt is open but this message did not answer it: it waits as a message.
    Unanswered,
}

/// A question open for the owner: an approval card he was sent, or his own turn's question.
struct OpenQuestion {
    leader: Row,
    pane: String,
    prompt: super::pane_prompt::OpenPrompt,
    /// An approval card (its leader is marked [`OWNER_CARD`]), not a plain question of his own.
    card: bool,
}

impl OpenQuestion {
    fn tag(&self) -> String {
        owner_card_tag(&self.leader.session, &self.prompt.id)
    }
}

/// Whether `words` read as a bare answer to some question: an option number, or yes or no.
fn bare_answer(words: &str) -> bool {
    let words = words.trim().to_lowercase();
    (!words.is_empty() && words.len() <= 2 && words.chars().all(|c| c.is_ascii_digit()))
        || matches!(
            words.as_str(),
            "y" | "n" | "yes" | "no" | "ok" | "네" | "예" | "응" | "아니" | "아니요" | "아니오"
        )
}

/// The `owner_wait` marker of a turn whose approval card was sent to the owner, and of one whose
/// card he no longer needs to answer.
const OWNER_CARD: &str = "owner:";
const OWNER_CARD_DONE: &str = "owner-done:";

/// D-3: whether `prompt` offers to spend (credits, overage, a quota reset, another account,
/// provider or model), by the spend guard's one recognition. Like an approval it is the owner's
/// alone: never answered by the supervisor or a member.
fn offers_spend(prompt: &super::pane_prompt::OpenPrompt) -> bool {
    crate::spend_guard::spend_offer(&serde_json::json!({
        "title": prompt.question,
        "options": prompt.options,
    }))
    .is_some()
}

/// Whether only the owner may answer `prompt`: an approval, or a spend offer.
fn owner_decides(prompt: &super::pane_prompt::OpenPrompt) -> bool {
    prompt.approval || offers_spend(prompt)
}

/// What a message held by its session's open question is told when its sender cannot answer
/// it: that a question is open and who can, never what it asks.
fn held_by_question(
    prompt: &super::pane_prompt::OpenPrompt,
    leader: &Row,
    owner: Option<&str>,
    kind: SessionKind,
) -> String {
    if owner_decides(prompt) && kind != SessionKind::Owner {
        return owner_elsewhere();
    }
    // In a shared channel the owner's turn is everybody's: its question is answered by anyone.
    let owners = owner_decides(prompt)
        || (kind != SessionKind::Channel
            && leader
                .requester(owner)
                .is_some_and(|requester| rank(&requester, owner) == 3));
    if owners {
        crate::locale::text(
            "이 대화에 질문이 열려 있고, 소유자만 답할 수 있습니다. 이 메시지는 그 다음에 처리합니다.",
            "A question is open here and only the owner can answer it. This message is taken up after it.",
        )
    } else if kind == SessionKind::Channel {
        crate::locale::text(
            "이 채널에 질문이 열려 있습니다. 질문을 받은 사람이나 이 채널의 다른 멤버가 질문 카드에 답할 수 있습니다. 이 메시지는 그 다음에 처리합니다.",
            "A question is open in this channel; the person it asked or another member of this channel can answer it on its card. This message is taken up after it.",
        )
    } else {
        crate::locale::text(
            "이 대화에 질문이 열려 있고, 질문을 받은 사람이 질문 카드에 답할 수 있습니다. 이 메시지는 그 다음에 처리합니다.",
            "A question is open here; the person it asked can answer it on its card. This message is taken up after it.",
        )
    }
}

fn owner_card_mark(prompt: &str) -> String {
    format!("{OWNER_CARD}{prompt}")
}

/// The short tag that names one approval card, stable for its session and prompt.
fn owner_card_tag(session: &str, prompt: &str) -> String {
    crate::report_gate::state_hash(&format!("{session}\n{prompt}"))
        .chars()
        .take(4)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// What an owner-only decision (a payment, an irreversible approval, a setting) asked outside the
/// owner's own conversation tells whoever tries it there: where the owner makes it.
fn owner_elsewhere() -> String {
    crate::locale::text(
        "이 결정은 소유자가 Ferryx 앱이나 소유자의 DM에서만 할 수 있습니다. 여기서 쓴 말은 답으로 쓰지 않습니다.",
        "Only the owner decides this, in the Ferryx app or his direct message; nothing written here answers it.",
    )
}

/// Whether `row` may speak into the running turn of `leader` in a session of `kind` (steer it or
/// answer its question), never as a webhook. In a shared channel every person may: the turn's
/// rights are the channel's, whoever spoke. Elsewhere only with the same rights as the turn: fewer
/// rights must not speak into it, and more would be cut to the turn's.
fn speaks_into(row: &Row, leader: &Row, owner: Option<&str>, kind: SessionKind) -> bool {
    if matches!(row.sender(), Sender::Webhook(_)) {
        return false;
    }
    match (row.requester(owner), leader.requester(owner)) {
        (Some(Requester::Person(_)), Some(Requester::Person(_)))
            if kind == SessionKind::Channel =>
        {
            true
        }
        (Some(speaker), Some(running)) => rank(&speaker, owner) == rank(&running, owner),
        _ => false,
    }
}

/// How many rights a requester has where they follow the speaker (3 is the owner): a turn of more
/// rights never starts in a pane whose process ran a turn of fewer
/// ([`Messages::needs_fresh_process`]).
fn rank(requester: &Requester, owner: Option<&str>) -> u8 {
    match requester {
        Requester::Person(principal) if Some(principal.as_str()) == owner => 3,
        Requester::Person(_) => 2,
        Requester::Webhook(_) => 1,
    }
}

/// The reply an origin shows for `state` and `outcome`.
pub(crate) fn reply_text(
    state: MessageState,
    outcome: Option<&TurnOutcome>,
    detail: Option<&str>,
) -> String {
    let detail = detail.map(detail_words);
    let detail = detail.as_deref();
    match (state, outcome) {
        (
            MessageState::Finished,
            Some(TurnOutcome::Finished {
                text, truncated, ..
            }),
        ) => {
            if *truncated {
                format!(
                    "{text}\n{}",
                    crate::locale::text("(답이 잘렸습니다)", "(the reply was cut short)")
                )
            } else {
                text.clone()
            }
        }
        (MessageState::Cancelled, _) => crate::locale::text("중지했습니다.", "Stopped."),
        (MessageState::Uncertain, _) => crate::locale::text(
            &format!(
                "이 메시지가 처리됐는지 알 수 없습니다. 다시 실행하지 않습니다.{}",
                detail
                    .map(|detail| format!(" ({detail})"))
                    .unwrap_or_default()
            ),
            &format!(
                "Whether this message ran cannot be known. It is not run again.{}",
                detail
                    .map(|detail| format!(" ({detail})"))
                    .unwrap_or_default()
            ),
        ),
        (_, Some(TurnOutcome::Failed { message, .. })) => crate::locale::text(
            &format!("실패했습니다: {message}"),
            &format!("It failed: {message}"),
        ),
        _ => crate::locale::text(
            &format!(
                "실패했습니다: {}",
                detail.unwrap_or("이유를 알 수 없습니다")
            ),
            &format!("It failed: {}", detail.unwrap_or("no reason given")),
        ),
    }
}

/// A stored failure `detail` in the owner's language where the hub knows its words.
fn detail_words(detail: &str) -> String {
    if detail == FILES_LEFT_BEHIND {
        return crate::locale::text(
            "실행하지 않았습니다. 첨부 파일이 수퍼바이저가 옮겨지기 전 컴퓨터에 남아 있습니다. 파일을 다시 첨부해 보내세요.",
            "Not run: its files stayed on the computer the supervisor moved from. Attach them again and resend.",
        );
    }
    detail.to_owned()
}

/// Why a message did not start (`spend_guard::hold`'s reason), in the owner's language.
/// What a stopped turn whose agent goes on working tells its sender.
fn held_words(why: &str) -> String {
    if why == super::usage_limits::STOPPED {
        crate::locale::text(
            "오너가 모든 작업을 멈춰 두어 시작하지 않았습니다. 오너가 다시 시작하라고 하면 받습니다.",
            "Not started: everything is stopped until the owner says resume.",
        )
    } else if why.starts_with("the daily usage limit") {
        crate::locale::text(
            "오늘 사용량 한도에 닿아 시작하지 않았습니다. 한도가 풀린 뒤 다시 보내 주세요.",
            &format!("Not started: {why}. Send it again once the limit resets."),
        )
    } else if why.starts_with("this task's usage limit") {
        crate::locale::text(
            "이 작업의 사용량 한도에 닿아 시작하지 않았습니다. 오너가 한도를 올리면 다시 보내 주세요.",
            &format!("Not started: {why}. Send it again once the owner raises it."),
        )
    } else {
        crate::locale::text(
            "이 에이전트는 지금 막혀 있어 시작하지 않았습니다. 오너가 다시 시작하라고 하면 풀립니다.",
            &format!("Not started: {why}."),
        )
    }
}

/// `submission` within [`MAX_TEXT_CHARS`]: a person's or webhook's longer text is refused with
/// words to show them; hub-made text is cut with a marker, since refusing it would leave it
/// queued and offered again forever.
fn bounded(submission: &Submission) -> Result<std::borrow::Cow<'_, Submission>, MessageError> {
    let chars = submission.text.chars().count();
    if chars <= MAX_TEXT_CHARS {
        return Ok(std::borrow::Cow::Borrowed(submission));
    }
    if matches!(submission.sender, SenderIn::Internal { .. }) {
        let kept = MAX_TEXT_CHARS - 100;
        let mut cut = submission.clone();
        cut.text = submission.text.chars().take(kept).collect();
        cut.text
            .push_str(&format!("\n[{} characters cut]", chars - kept));
        return Ok(std::borrow::Cow::Owned(cut));
    }
    Err(MessageError::new(
        MESSAGE_TOO_LONG,
        crate::locale::text(
            &format!("메시지가 너무 깁니다({chars}자). 한 번에 {MAX_TEXT_CHARS}자까지 보낼 수 있습니다. 나눠 보내거나 파일로 첨부해 주세요."),
            &format!("The message is too long ({chars} characters). Up to {MAX_TEXT_CHARS} fit in one message; split it or attach it as a file."),
        ),
    ))
}

static INSTALLED: Mutex<Option<Arc<Messages>>> = Mutex::new(None);

/// Makes `messages` the route of the running hub generation (`None` at its end).
pub fn install(messages: Option<Arc<Messages>>) {
    *INSTALLED.lock().unwrap_or_else(PoisonError::into_inner) = messages;
}

/// The message route of the running hub generation; `None` while no generation runs one (the
/// caller refuses with "the supervisor is not running").
pub fn installed() -> Option<Arc<Messages>> {
    INSTALLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The message route of one hub generation.
pub struct Messages {
    pool: SqlitePool,
    sessions: Arc<PaneSessions>,
    fleet: Option<Arc<dyn FleetSource>>,
    defaults: SessionDefaults,
    wake: Arc<Notify>,
    results: broadcast::Sender<MessageEvent>,
    /// Turn results the daemon reported, waiting for the next step to settle them.
    outcomes: Arc<Mutex<HashMap<String, TurnOutcome>>>,
    /// Messages whose result a task waits for.
    waiting: Arc<Mutex<HashSet<String>>>,
    steps: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Counts committed settlements, so [`Self::ask`] wakes on one instead of polling.
    settled: tokio::sync::watch::Sender<u64>,
    /// Names this hub process in `held_work` claims; new after a restart.
    claimant: String,
    /// Per running turn, the last progress mark its pane showed and when it changed.
    progress: Mutex<HashMap<String, (String, std::time::Instant)>>,
    /// [`TURN_DEADLINE`], in milliseconds; shorter in tests.
    turn_deadline_ms: std::sync::atomic::AtomicU64,
    /// When each session's conversation was last asked for the answers of turns its agent
    /// started itself ([`later`]).
    later_asked: Mutex<HashMap<String, std::time::Instant>>,
}

impl Messages {
    pub fn new(
        pool: SqlitePool,
        sessions: Arc<PaneSessions>,
        fleet: Option<Arc<dyn FleetSource>>,
        defaults: SessionDefaults,
    ) -> Self {
        Self {
            pool,
            sessions,
            fleet,
            defaults,
            wake: Arc::new(Notify::new()),
            results: broadcast::channel(RESULT_BACKLOG).0,
            outcomes: Arc::default(),
            waiting: Arc::default(),
            steps: Mutex::default(),
            settled: tokio::sync::watch::channel(0).0,
            claimant: uuid::Uuid::new_v4().to_string(),
            progress: Mutex::default(),
            turn_deadline_ms: std::sync::atomic::AtomicU64::new(
                u64::try_from(TURN_DEADLINE.as_millis()).unwrap_or(u64::MAX),
            ),
            later_asked: Mutex::default(),
        }
    }

    /// Sets how long a turn may show no progress (tests).
    #[cfg(test)]
    pub(crate) fn set_turn_deadline(&self, deadline: Duration) {
        self.turn_deadline_ms.store(
            u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn sessions(&self) -> &Arc<PaneSessions> {
        &self.sessions
    }

    fn tools(&self) -> &Arc<PaneTools> {
        self.sessions.tools()
    }

    /// Replies for app surfaces as their messages settle. A subscriber that missed some reads
    /// them with [`Self::message`].
    pub fn subscribe(&self) -> broadcast::Receiver<MessageEvent> {
        self.results.subscribe()
    }

    /// Submits `submission` and waits until it settles, for hub work that needs the reply (a
    /// project brief). Woken by each committed settlement, never by polling; past `timeout` it
    /// answers [`MESSAGE_TIMEOUT`] while the message goes on.
    pub async fn ask(
        &self,
        submission: Submission,
        timeout: Duration,
    ) -> Result<Message, MessageError> {
        let mut settled = self.settled.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        let request_id = self.submit(submission).await?.request_id;
        loop {
            let message = self.message(&request_id).await?.ok_or_else(|| {
                MessageError::new(MESSAGE_STORE, "a stored message could not be read back")
            })?;
            if message.state.is_final() {
                return Ok(message);
            }
            match tokio::time::timeout_at(deadline, settled.changed()).await {
                Ok(Ok(())) => {}
                // The route ended with its generation: the message stays stored.
                Ok(Err(_)) | Err(_) => {
                    return Err(MessageError::new(
                        MESSAGE_TIMEOUT,
                        format!("message {request_id} has not settled yet"),
                    ))
                }
            }
        }
    }

    /// The hub database the route stores its messages in.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// The message `request_id`.
    pub async fn message(&self, request_id: &str) -> Result<Option<Message>, MessageError> {
        let Some(row) = self.row(request_id).await? else {
            return Ok(None);
        };
        self.view(&row).await.map(Some)
    }

    /// The newest `limit` messages of `session`, oldest first.
    pub async fn recent(&self, session: &str, limit: i64) -> Result<Vec<Message>, MessageError> {
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM (
                 SELECT * FROM supervisor_messages WHERE session = ? ORDER BY seq DESC LIMIT ?)
              ORDER BY seq"
        ))
        .bind(session)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut messages = Vec::with_capacity(rows.len());
        // A fallback's row is shown inside the message it answers.
        for row in rows
            .iter()
            .filter(|row| !parity::is_fallback(&row.request_id))
        {
            messages.push(self.view(row).await?);
        }
        Ok(messages)
    }

    /// Cancels a message that waits (accepted), for its sender or the owner. An edit is a cancel
    /// and a new submission. A message handed over already is stopped with [`Self::stop`].
    pub async fn cancel(&self, request_id: &str, by: &SenderIn) -> Result<(), MessageError> {
        let row = self.row(request_id).await?.ok_or_else(|| {
            MessageError::new(MESSAGE_UNKNOWN, format!("no message {request_id}"))
        })?;
        self.may_cancel(&row, by).await?;
        let lock = self.step_lock(&row.session);
        let _held = lock.lock().await;
        let mut tx = self.pool.begin().await?;
        let posted = cancel_in(&mut tx, &row).await?;
        tx.commit().await?;
        self.after_commit(&row.session, posted.into_iter().collect())
            .await
    }

    /// Replaces a message that waits with `submission`, for its sender or the owner (an edit):
    /// the new message is stored and the old one cancelled in one transaction, so a replacement
    /// that is refused leaves the old message waiting. A repeated replacement is the same message.
    pub async fn replace(
        &self,
        request_id: &str,
        by: &SenderIn,
        submission: Submission,
    ) -> Result<Accepted, MessageError> {
        let row = self.row(request_id).await?.ok_or_else(|| {
            MessageError::new(MESSAGE_UNKNOWN, format!("no message {request_id}"))
        })?;
        self.may_cancel(&row, by).await?;
        let lock = self.step_lock(&row.session);
        let _held = lock.lock().await;
        let (stored, repeated) = self
            .store_replacing(&submission, Some(&row), row.quoted)
            .await?;
        if !repeated {
            self.progress(&submission.request_id).await?;
        }
        self.wake.notify_one();
        Ok(Accepted {
            request_id: stored.request_id.clone(),
            session: stored.session.clone(),
            state: stored.state(),
            repeated,
            joined: stored.joined.clone(),
        })
    }

    async fn may_cancel(&self, row: &Row, by: &SenderIn) -> Result<(), MessageError> {
        let owner = self.owner().await?;
        let allowed = match (by, row.sender()) {
            (SenderIn::Person(principal), _) if owner.as_deref() == Some(principal.as_str()) => {
                true
            }
            (SenderIn::Person(principal), Sender::Person(sender) | Sender::Owner(sender)) => {
                *principal == sender
            }
            (SenderIn::Webhook(source), Sender::Webhook(sender)) => *source == sender,
            _ => false,
        };
        if !allowed {
            return Err(MessageError::new(
                STOP_NOT_ALLOWED,
                "only the owner and the message's sender may cancel it",
            ));
        }
        Ok(())
    }

    async fn view(&self, row: &Row) -> Result<Message, MessageError> {
        if let Some(message) = self.passed_on_view(row).await? {
            return Ok(message);
        }
        let state = row.state();
        let leader = match &row.joined {
            Some(leader) => self.row(leader).await?,
            None => None,
        };
        let result = row
            .outcome()
            .or_else(|| leader.as_ref().and_then(Row::outcome));
        let reply = state
            .is_final()
            .then(|| reply_text(state, result.as_ref(), row.detail.as_deref()));
        Ok(Message {
            request_id: row.request_id.clone(),
            session: row.session.clone(),
            sender: row.sender(),
            origin: row.origin()?,
            text: row.text.clone(),
            state,
            joined: row.joined.clone(),
            detail: row.detail.clone(),
            stopping: row.stopping_at.is_some() && !state.is_final(),
            result,
            reply,
            accepted_at: row.accepted_at.clone(),
        })
    }

    async fn row(&self, request_id: &str) -> Result<Option<Row>, MessageError> {
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages WHERE request_id = ?"
        ))
        .bind(request_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The installation owner, `None` when none (or several) is set.
    async fn owner(&self) -> Result<Option<String>, MessageError> {
        self.owner_checked().await.map(|(owner, _)| owner)
    }

    /// The installation owner, or the refusal reason when none (or several) is configured.
    async fn owner_checked(&self) -> Result<(Option<String>, Option<String>), MessageError> {
        match admission::installation_owner(&self.pool).await {
            Ok(owner) => Ok((Some(owner), None)),
            Err(AdmissionError::Unauthorized(reason)) => Ok((None, Some(reason))),
            Err(error) => Err(MessageError::new(error.code(), error.to_string())),
        }
    }

    /// Checks whether a single installation owner is configured; returns the reason when not.
    pub(crate) async fn check_owner(&self) -> Result<(), String> {
        match admission::installation_owner(&self.pool).await {
            Ok(_) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Stores `submission` and wakes the hand-over. See the module notes.
    pub async fn submit(&self, submission: Submission) -> Result<Accepted, MessageError> {
        self.submit_marked(submission, false, true).await
    }

    /// [`Self::submit`] for a message carrying words someone else wrote (a forward or share): its
    /// turn reads and reports only and a submit it makes waits for the owner, whoever sent it.
    pub async fn submit_quoted(&self, submission: Submission) -> Result<Accepted, MessageError> {
        self.submit_marked(submission, true, true).await
    }

    /// [`Self::submit`] or [`Self::submit_quoted`] from inside a step of the session, which holds
    /// its step lock: a message the hub makes there (the owner's fallback re-run) answers no
    /// prompt, so it neither takes the lock again nor looks for one.
    pub(super) async fn submit_in_step(
        &self,
        submission: Submission,
        quoted: bool,
    ) -> Result<Accepted, MessageError> {
        self.submit_marked(submission, quoted, false).await
    }

    async fn submit_marked(
        &self,
        submission: Submission,
        quoted: bool,
        may_answer: bool,
    ) -> Result<Accepted, MessageError> {
        let (row, repeated) = self.store_replacing(&submission, None, quoted).await?;
        if !repeated && !quoted && may_answer {
            // It takes the step lock of the session it answers into itself (the lock rule).
            self.answer_open_prompt(&row).await?;
        }
        let row = self.row(&row.request_id).await?.unwrap_or(row);
        if !repeated {
            self.progress(&submission.request_id).await?;
        }
        self.wake.notify_one();
        Ok(Accepted {
            request_id: row.request_id.clone(),
            session: row.session.clone(),
            state: row.state(),
            repeated,
            joined: row.joined.clone(),
        })
    }

    async fn store(&self, submission: &Submission) -> Result<(Row, bool), MessageError> {
        self.store_replacing(submission, None, false).await
    }

    async fn store_replacing(
        &self,
        submission: &Submission,
        replaces: Option<&Row>,
        quoted: bool,
    ) -> Result<(Row, bool), MessageError> {
        let submission = &*bounded(submission)?;
        if submission.request_id.trim().is_empty() || submission.text.trim().is_empty() {
            return Err(MessageError::new(
                MESSAGE_INVALID,
                "a message needs a request id and text",
            ));
        }
        let owner = self.owner().await?;
        let (sender, batch_key) = match &submission.sender {
            SenderIn::Person(principal) if owner.as_deref() == Some(principal.as_str()) => {
                (Sender::Owner(principal.clone()), None)
            }
            SenderIn::Person(principal) => (Sender::Person(principal.clone()), None),
            SenderIn::Webhook(source) => (Sender::Webhook(source.clone()), None),
            SenderIn::Internal { source, goal } => (Sender::Internal(source.clone()), goal.clone()),
        };
        if let Some(row) = self.row(&submission.request_id).await? {
            return self.repeated(row, &sender, submission);
        }
        let routed = Routed {
            session: match &submission.sender {
                SenderIn::Internal { .. } => self.event_session(&submission.origin).await?,
                _ => self.route(submission, &sender).await?,
            },
            origin: submission.origin.clone(),
        };
        let address = routed.origin.address();
        let origin_json = serde_json::to_string(&routed.origin)
            .map_err(|error| MessageError::new(MESSAGE_INVALID, error.to_string()))?;
        let post_state = if matches!(routed.origin.reply, Reply::Silent | Reply::Report { .. }) {
            "none"
        } else {
            "pending"
        };
        let mut tx = self.pool.begin().await?;
        let mut posted = None;
        if let Some(old) = replaces {
            if old.session != routed.session {
                return Err(MessageError::new(
                    MESSAGE_INVALID,
                    "a message is replaced in its own session",
                ));
            }
            posted = cancel_in(&mut tx, old).await?;
        }
        let inserted = sqlx::query(
            "INSERT INTO supervisor_messages
                (request_id, session, sender_kind, sender, origin_json, origin_address, text,
                 batch_key, post_state, quoted, seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                     (SELECT COALESCE(MAX(seq), 0) + 1 FROM supervisor_messages))
             ON CONFLICT(request_id) DO NOTHING",
        )
        .bind(&submission.request_id)
        .bind(&routed.session)
        .bind(sender.kind())
        .bind(sender.id())
        .bind(&origin_json)
        .bind(&address)
        .bind(&submission.text)
        .bind(&batch_key)
        .bind(post_state)
        .bind(quoted)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            // Stored meanwhile under this id: nothing of this call is kept, the old one waits on.
            drop(tx);
            let row = self.row(&submission.request_id).await?.ok_or_else(|| {
                MessageError::new(MESSAGE_STORE, "a stored message could not be read back")
            })?;
            return self.repeated(row, &sender, submission);
        }
        tx.commit().await?;
        if let Some(old) = replaces {
            self.after_commit(&old.session, posted.into_iter().collect())
                .await?;
        }
        let row = self.row(&submission.request_id).await?.ok_or_else(|| {
            MessageError::new(MESSAGE_STORE, "a stored message could not be read back")
        })?;
        self.after_store(&row).await;
        Ok((row, false))
    }

    /// The stored message of a request id submitted again: the same message, or a conflict.
    fn repeated(
        &self,
        row: Row,
        sender: &Sender,
        submission: &Submission,
    ) -> Result<(Row, bool), MessageError> {
        // An internal message's origin is the one of the work it reports on, not the submitted one.
        let other_origin = !matches!(sender, Sender::Internal(_))
            && row.origin_address != submission.origin.address();
        if row.text != submission.text || row.sender() != *sender || other_origin {
            return Err(MessageError::new(
                MESSAGE_CONFLICT,
                format!(
                    "request id {} was used for another message",
                    submission.request_id
                ),
            ));
        }
        Ok((row, true))
    }

    /// The session that answers hub events: the shared channel's own session
    /// when they are reported into a channel that has one, so the owner's conversation never
    /// writes into a shared channel; the default session otherwise.
    async fn event_session(&self, submitted: &Origin) -> Result<String, MessageError> {
        if let Reply::Report { session: key, .. } = &submitted.reply {
            let address = SessionKey::new(
                key.platform.as_str(),
                key.guild_id.as_deref(),
                key.channel_id.as_str(),
                None::<String>,
                "",
            )
            .storage_key();
            if let Some(row) = self.sessions.by_address(&address).await? {
                if row.kind == SessionKind::Channel {
                    return Ok(row.session);
                }
            }
        }
        self.default_session().await?;
        Ok(DEFAULT_SESSION.to_owned())
    }

    /// The session a new message goes to, created when it does not exist yet.
    async fn route(
        &self,
        submission: &Submission,
        sender: &Sender,
    ) -> Result<String, MessageError> {
        if let (Place::Channel { address }, Sender::Owner(_) | Sender::Person(_)) =
            (&submission.origin.place, sender)
        {
            return self
                .addressed_session(
                    address,
                    SessionKind::Channel,
                    format!("channel:{address}"),
                    readable(submission),
                    channel_title(address),
                    submission.cwd.as_deref(),
                )
                .await;
        }
        match sender {
            Sender::Owner(_) => {
                let session = submission
                    .session
                    .clone()
                    .unwrap_or_else(|| DEFAULT_SESSION.to_owned());
                if session == DEFAULT_SESSION {
                    self.default_session().await?;
                    return Ok(session);
                }
                let row = self.sessions.load(&session).await?;
                if row.kind != SessionKind::Owner {
                    return Err(MessageError::new(
                        super::pane_session::SESSION_CONFLICT,
                        format!("session {session} is not one of the owner's sessions"),
                    ));
                }
                Ok(session)
            }
            Sender::Internal(_) => {
                self.default_session().await?;
                Ok(DEFAULT_SESSION.to_owned())
            }
            Sender::Person(principal) => {
                let address = format!("person:{principal}");
                self.addressed_session(
                    &address,
                    SessionKind::Person,
                    address.clone(),
                    readable(submission),
                    person_title(principal),
                    submission.cwd.as_deref(),
                )
                .await
            }
            Sender::Webhook(source) => {
                let address = format!("webhook:{source}");
                self.addressed_session(
                    &address,
                    SessionKind::Webhook,
                    address.clone(),
                    None,
                    source.to_owned(),
                    submission.cwd.as_deref(),
                )
                .await
            }
        }
    }

    async fn default_session(&self) -> Result<SessionRow, MessageError> {
        Ok(self
            .sessions
            .open(NewSession {
                session: DEFAULT_SESSION.to_owned(),
                kind: SessionKind::Owner,
                address: None,
                title: crate::locale::text("수퍼바이저", "Supervisor"),
                cwd: self.defaults.cwd.clone(),
                choice: self.defaults.choice.clone(),
            })
            .await?)
    }

    /// The live session serving `address`, or a new one. A retired session's name is not taken
    /// again: the new session gets a fresh one.
    async fn addressed_session(
        &self,
        address: &str,
        kind: SessionKind,
        name: String,
        named: Option<&str>,
        generated: String,
        cwd: Option<&str>,
    ) -> Result<String, MessageError> {
        if let Some(row) = self.sessions.by_address(address).await? {
            // A session made before its real name was known takes it now (S2-05).
            if let Some(named) = named.filter(|named| *named != row.title) {
                self.sessions
                    .name_generated(&row.session, &generated, named)
                    .await?;
            }
            return Ok(row.session);
        }
        let title = named.map_or(generated, str::to_owned);
        let new = |session: String| NewSession {
            session,
            kind,
            address: Some(address.to_owned()),
            title: title.clone(),
            cwd: cwd.unwrap_or(&self.defaults.cwd).to_owned(),
            choice: self.defaults.choice.clone(),
        };
        match self.sessions.open(new(name.clone())).await {
            Ok(row) => Ok(row.session),
            Err(error) if error.code == SESSION_RETIRED => Ok(self
                .sessions
                .open(new(format!("{name}:{}", uuid::Uuid::new_v4().simple())))
                .await?
                .session),
            Err(error) => Err(error.into()),
        }
    }

    /// Stores `submission` and types it into the running turn of its session, without
    /// interrupting it: the two share that turn and its reply goes to each origin once. Limits are
    /// asked for it as for any message. With no running turn, a turn not typed yet, a turn that
    /// answers hub events, or a sender with other rights than that turn's requester, it waits as
    /// an ordinary message.
    pub async fn steer(&self, submission: Submission) -> Result<Accepted, MessageError> {
        let (row, repeated) = self.store(&submission).await?;
        if repeated || row.state() != MessageState::Accepted || row.sender_kind == "internal" {
            self.wake.notify_one();
            return Ok(Accepted {
                request_id: row.request_id,
                session: row.session,
                state: MessageState::parse(&row.state),
                repeated,
                joined: row.joined.clone(),
            });
        }
        // While a prompt is open, a reply answers it or waits; it is never typed into the prompt.
        // The answer takes its own step lock (the lock rule), the join this session's.
        if !row.quoted && self.answer_open_prompt(&row).await? == PromptReply::NoPrompt {
            let lock = self.step_lock(&row.session);
            let _held = lock.lock().await;
            self.join_running(&row).await?;
        }
        self.wake.notify_one();
        let row = self.row(&row.request_id).await?.unwrap_or(row);
        Ok(Accepted {
            request_id: row.request_id.clone(),
            session: row.session.clone(),
            state: row.state(),
            repeated,
            joined: row.joined.clone(),
        })
    }

    /// "Send now" on a queued message: the stored row itself joins the running turn under
    /// [`Self::steer`]'s rules, keeping its sender and origin. Where it may not join it stays
    /// queued. `by` needs the right to cancel it.
    pub async fn steer_queued(
        &self,
        request_id: &str,
        by: &SenderIn,
    ) -> Result<Accepted, MessageError> {
        let unknown = || MessageError::new(MESSAGE_UNKNOWN, format!("no message {request_id}"));
        let row = self.row(request_id).await?.ok_or_else(unknown)?;
        self.may_cancel(&row, by).await?;
        let lock = self.step_lock(&row.session);
        let _held = lock.lock().await;
        let row = self.row(request_id).await?.ok_or_else(unknown)?;
        if row.state() == MessageState::Accepted && row.sender_kind != "internal" {
            self.join_running(&row).await?;
        }
        self.wake.notify_one();
        let row = self.row(request_id).await?.ok_or_else(unknown)?;
        Ok(Accepted {
            request_id: row.request_id.clone(),
            session: row.session.clone(),
            state: row.state(),
            repeated: false,
            joined: row.joined.clone(),
        })
    }

    /// Joins `row` to its session's running turn when [`Self::steer`] allows it.
    async fn join_running(&self, row: &Row) -> Result<(), MessageError> {
        let Some(leader) = self.leader(&row.session).await? else {
            return Ok(());
        };
        if leader.state() != MessageState::Typed
            || leader.sender_kind == "internal"
            || leader.quoted
            || row.quoted
        {
            return Ok(());
        }
        let owner = self.owner().await?;
        let session = self.sessions.load(&row.session).await?;
        if !speaks_into(row, &leader, owner.as_deref(), session.kind) {
            return Ok(());
        }
        let Some(pane) = session.pane.clone() else {
            return Ok(());
        };
        match self.admit(row).await? {
            Admission::Start => {}
            Admission::Taken => return Ok(()),
            Admission::Held(why) => return self.note(&row.request_id, &held_words(&why)).await,
            Admission::Refused(why) => return self.refuse(row, &why).await,
        }
        let typed = self.type_into(&leader, row, &pane, &session).await;
        if let Err(error) = held_work::release(&self.pool, &row.request_id, &self.claimant).await {
            tracing::warn!(%error, request = %row.request_id, "a message's start claim was not given back");
        }
        typed
    }

    /// Q-1: `row` answers the prompt the running turn of its session waits on, when that prompt
    /// was shown to where `row` came from (the app always shows it, a messenger once its card was
    /// posted) and its words pick an answer ([`pane_prompt::answer_of`]). The prompt is answered
    /// and `row` joins that turn, settling with it, instead of queueing behind it. An approval
    /// takes only the owner's answer; words that answer nothing stay a message and its sender is
    /// told a question is open.
    ///
    /// The lock rule: a task holds at most one step lock and never waits for a second while it
    /// holds one. This is called with none held and takes the lock of the one session it answers
    /// into, only for that answer, so the leader cannot settle between the answer and the join.
    /// (B1: the owner answering a card of his own session took his own lock twice and the hub
    /// stood still; two sessions answering into each other could each wait on the other.)
    async fn answer_open_prompt(&self, row: &Row) -> Result<PromptReply, MessageError> {
        if let Some(reply) = self.answer_owner_approval(row).await? {
            return Ok(reply);
        }
        let lock = self.step_lock(&row.session);
        let _held = lock.lock().await;
        self.answer_own_prompt(row, &row.text).await
    }

    /// [`Self::answer_open_prompt`] for the prompt of `row`'s own session, answered with `words`
    /// (its text, or what follows a tag naming that prompt). The caller holds that session's step
    /// lock.
    async fn answer_own_prompt(&self, row: &Row, words: &str) -> Result<PromptReply, MessageError> {
        let Some(leader) = self.leader(&row.session).await? else {
            return Ok(PromptReply::NoPrompt);
        };
        if leader.state() != MessageState::Typed || leader.request_id == row.request_id {
            return Ok(PromptReply::NoPrompt);
        }
        let session = self.sessions.load(&row.session).await?;
        let Some(pane) = session.pane.clone() else {
            return Ok(PromptReply::NoPrompt);
        };
        let host = Arc::clone(self.sessions.launcher().host());
        let Some(prompt) = host.read(&pane).await?.and_then(|reading| reading.prompt) else {
            return Ok(PromptReply::NoPrompt);
        };
        let origin = row.origin()?;
        // A messenger reply answers only a card posted to that same conversation.
        let shown = match &origin.reply {
            Reply::Messenger { .. } => {
                (leader.owner_wait.as_deref() == Some(prompt.id.as_str())
                    || leader.owner_wait == Some(owner_card_mark(&prompt.id)))
                    && origin.address() == leader.origin()?.address()
            }
            _ => true,
        };
        let owner = self.owner().await?;
        if !shown {
            let held = held_by_question(&prompt, &leader, owner.as_deref(), session.kind);
            self.tell_sender(row, &origin, &held).await?;
            return Ok(PromptReply::Unanswered);
        }
        // An approval is the owner's alone, and only in his own conversation: in a shared channel
        // nobody gives it, the owner included; his card reaches the app and his DM. Any other
        // answer follows the rule steering uses ([`speaks_into`]). The sender is told.
        let allowed = if owner_decides(&prompt) {
            session.kind == SessionKind::Owner
                && row
                    .requester(owner.as_deref())
                    .is_some_and(|requester| rank(&requester, owner.as_deref()) == 3)
        } else {
            speaks_into(row, &leader, owner.as_deref(), session.kind)
        };
        let Some(answer) = super::pane_prompt::answer_of(&prompt, words) else {
            let told = if allowed {
                crate::locale::text(
                    "질문이 열려 있습니다. 번호나 선택지 이름으로 답해 주세요. 이 메시지는 그 다음에 처리합니다.",
                    "A question is open. Answer it with the number or the option's name; this message is taken up after it.",
                )
            } else {
                held_by_question(&prompt, &leader, owner.as_deref(), session.kind)
            };
            self.tell_sender(row, &origin, &told).await?;
            return Ok(PromptReply::Unanswered);
        };
        if !allowed {
            let refused = if owner_decides(&prompt) {
                owner_elsewhere()
            } else {
                crate::locale::text(
                    "이 작업은 다른 권한으로 실행 중이라 그 질문에 답할 수 없습니다. 이 메시지는 답으로 쓰지 않았습니다.",
                    "This turn runs with other rights, so you cannot answer its question; your message was not taken as the answer.",
                )
            };
            self.tell_sender(row, &origin, &refused).await?;
            return Ok(PromptReply::Unanswered);
        }
        if let Err(error) = host.answer(&pane, &prompt, answer, &row.request_id).await {
            // The prompt changed or closed before the answer reached it: the reply is not run
            // later as an order of its own; its sender is told.
            tracing::warn!(%error, request = %row.request_id, "a reply to an open prompt was not given to it");
            self.missed_answer(row, &origin).await?;
            return Ok(PromptReply::Answered);
        }
        // Typed, not handed: the agent took it as the prompt's answer, so it settles with the
        // turn rather than as a steered message the pane never took. No handed text: it was
        // never typed as a message, so the turn's result stays the leader's ([`Self::steered`]).
        sqlx::query(&format!(
            "UPDATE supervisor_messages
                SET joined = ?, state = 'typed', handed_text = NULL, typed_at = {NOW}, detail = NULL
              WHERE request_id = ? AND state = 'accepted'"
        ))
        .bind(&leader.request_id)
        .bind(&row.request_id)
        .execute(&self.pool)
        .await?;
        self.obligation_question(&leader, false).await;
        Ok(PromptReply::Answered)
    }

    /// MINOR 7: an approval in a turn of a channel, a webhook or another person runs with rights
    /// only the owner may grant, so he gets its full card (what is asked, the options, which
    /// conversation and who asked) through the owner notice, which reaches his DM and the app.
    /// The origin gets only the line that it waits for the owner. Without an owner nobody
    /// approves, and the origin is told so.
    async fn ask_owner(
        &self,
        leader: &Row,
        prompt: &super::pane_prompt::OpenPrompt,
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let mark = owner_card_mark(&prompt.id);
        if leader.owner_wait.as_deref() == Some(mark.as_str()) {
            return Ok(());
        }
        let claimed = sqlx::query(
            "UPDATE supervisor_messages SET owner_wait = ? WHERE request_id = ? AND owner_wait IS NOT ?",
        )
        .bind(&mark)
        .bind(&leader.request_id)
        .bind(&mark)
        .execute(&self.pool)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(());
        }
        let owner = self.owner().await?;
        let origin = leader.origin()?;
        // D-3: a spend offer nobody owns is declined with its refusing option; the turn goes on.
        let declined =
            owner.is_none() && offers_spend(prompt) && self.decline_spend(leader, prompt).await?;
        let notice = if declined {
            crate::locale::text(
                "비용을 쓰자는 제안이 있었지만 결정할 소유자가 없어 거절했습니다. 작업은 이어집니다.",
                "It offered to spend; with nobody as owner to decide, it was declined and the work goes on.",
            )
        } else if owner.is_some() {
            crate::locale::text(
                "소유자의 확인을 기다리고 있습니다. 소유자가 Ferryx 앱이나 자신의 DM에서 답하면 이어서 진행합니다.",
                "This is waiting for the owner, who answers in the Ferryx app or his direct message. It goes on once he does.",
            )
        } else {
            crate::locale::text(
                "이 작업은 소유자의 승인이 필요하지만 소유자가 정해져 있지 않아 아무도 승인할 수 없습니다.",
                "This needs the owner's approval, but no owner is set, so nobody can approve it.",
            )
        };
        if let Reply::Messenger { session: reply } = &origin.reply {
            let mut conn = self.pool.acquire().await?;
            let queued = crate::chat::reply::enqueue_reply(&mut conn, reply, &notice)
                .await
                .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
            drop(conn);
            if let Some(id) = queued {
                crate::chat::reply::post_queued(&self.pool, id, reply).await;
            }
        } else {
            self.note(&leader.request_id, &notice).await?;
        }
        if owner.is_none() {
            return Ok(());
        }
        let asker = match leader.sender() {
            Sender::Webhook(source) => format!("webhook {source}"),
            Sender::Owner(id) | Sender::Person(id) | Sender::Internal(id) => id,
        };
        let card = format!(
            "{} [{}]
{}",
            if offers_spend(prompt) {
                crate::locale::text(
                    &format!("비용 제안 - {} ({asker}), 거절 권장:", session.title),
                    &format!(
                        "Spend offer in {} by {asker}; No is recommended:",
                        session.title
                    ),
                )
            } else {
                crate::locale::text(
                    &format!("승인 요청 - {} ({asker}):", session.title),
                    &format!("Approval asked in {} by {asker}:", session.title),
                )
            },
            owner_card_tag(&leader.session, &prompt.id),
            prompt.card(),
        );
        // A decision the owner must make: the gate sends it whatever language its question is in.
        let report = crate::report_gate::Report::new(
            uuid::Uuid::new_v4().to_string(),
            "hub",
            format!(
                "{}{}",
                crate::report_gate::APPROVAL_TOPIC,
                owner_card_tag(&leader.session, &prompt.id)
            ),
            crate::report_gate::Salience::Decision,
            &card,
        );
        if let Err(error) =
            crate::owner_alert::notify_report(&self.pool, self.sessions.owner_session(), &report)
                .await
        {
            tracing::warn!(%error, request = %leader.request_id, "an approval card was not sent to the owner");
        }
        Ok(())
    }

    /// Answers the spend offer `prompt` in the pane of `leader` with its refusing option. False when
    /// it has none or the pane did not take the answer.
    async fn decline_spend(
        &self,
        leader: &Row,
        prompt: &super::pane_prompt::OpenPrompt,
    ) -> Result<bool, MessageError> {
        let Some(index) = super::autonomy::decline_index(&prompt.options) else {
            return Ok(false);
        };
        let Some(answer) = super::pane_prompt::answer_of(prompt, &(index + 1).to_string()) else {
            return Ok(false);
        };
        let Some(pane) = self.sessions.load(&leader.session).await?.pane else {
            return Ok(false);
        };
        let host = Arc::clone(self.sessions.launcher().host());
        let request = format!("{}:decline", leader.request_id);
        match host.answer(&pane, prompt, answer, &request).await {
            Ok(()) => Ok(true),
            Err(error) => {
                tracing::warn!(%error, request = %leader.request_id, "a spend offer nobody owns was not declined");
                Ok(false)
            }
        }
    }

    /// Tells the owner, once, that the approval card of `leader` is done: its prompt was
    /// decided or closed elsewhere, or its turn ended.
    async fn close_owner_card(&self, leader: &Row) -> Result<(), MessageError> {
        let Some(prompt) = leader
            .owner_wait
            .as_deref()
            .and_then(|wait| wait.strip_prefix(OWNER_CARD))
        else {
            return Ok(());
        };
        let done = format!("{OWNER_CARD_DONE}{prompt}");
        let claimed = sqlx::query(
            "UPDATE supervisor_messages SET owner_wait = ? WHERE request_id = ? AND owner_wait = ?",
        )
        .bind(&done)
        .bind(&leader.request_id)
        .bind(owner_card_mark(prompt))
        .execute(&self.pool)
        .await?;
        if claimed.rows_affected() == 1 {
            let tag = owner_card_tag(&leader.session, prompt);
            let words = crate::locale::text(
                &format!("[{tag}] 승인 요청이 처리되었거나 닫혔습니다. 더 답할 필요가 없습니다."),
                &format!(
                    "[{tag}] That approval was decided or closed; no answer is needed any more."
                ),
            );
            if let Err(error) =
                crate::owner_alert::notify_owner(&self.pool, self.sessions.owner_session(), &words)
                    .await
            {
                tracing::warn!(%error, request = %leader.request_id, "the owner was not told an approval closed");
            }
        }
        Ok(())
    }

    /// The approval cards the owner was sent whose turn still runs: those whose pane still shows
    /// the card's prompt, and whether any other card is stale (its prompt changed or closed and
    /// the next step has not told him yet).
    async fn owner_approvals(&self) -> Result<(Vec<OpenQuestion>, bool), MessageError> {
        let leaders: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE state = 'typed' AND joined IS NULL AND owner_wait LIKE '{OWNER_CARD}%'
              ORDER BY seq"
        ))
        .fetch_all(&self.pool)
        .await?;
        let host = Arc::clone(self.sessions.launcher().host());
        let mut open = Vec::new();
        let mut stale = false;
        for leader in leaders {
            let pane = self.sessions.load(&leader.session).await?.pane;
            let prompt = match &pane {
                Some(pane) => host.read(pane).await?.and_then(|reading| reading.prompt),
                None => None,
            };
            match (pane, prompt) {
                (Some(pane), Some(prompt))
                    if owner_decides(&prompt)
                        && leader.owner_wait == Some(owner_card_mark(&prompt.id)) =>
                {
                    open.push(OpenQuestion {
                        leader,
                        pane,
                        prompt,
                        card: true,
                    });
                }
                _ => stale = true,
            }
        }
        Ok((open, stale))
    }

    /// The prompt the running turn of `row`'s own session waits on, if any.
    async fn own_question(&self, row: &Row) -> Result<Option<OpenQuestion>, MessageError> {
        let Some(leader) = self.leader(&row.session).await? else {
            return Ok(None);
        };
        if leader.state() != MessageState::Typed || leader.request_id == row.request_id {
            return Ok(None);
        }
        let Some(pane) = self.sessions.load(&row.session).await?.pane else {
            return Ok(None);
        };
        let host = Arc::clone(self.sessions.launcher().host());
        let Some(prompt) = host.read(&pane).await?.and_then(|reading| reading.prompt) else {
            return Ok(None);
        };
        Ok(Some(OpenQuestion {
            leader,
            pane,
            prompt,
            card: false,
        }))
    }

    /// MINOR 7: the owner's words in his own conversation (DM or app) answer an approval card he
    /// was sent, in another session or his own. The open questions are those cards and the
    /// question of his own running turn. Words that fit exactly one answer it; a tag (`#tag 1`)
    /// picks one. Words that fit more than one are asked back with every open question and its
    /// tag, and never run as a turn of their own (M1); a bare answer while a card just went stale
    /// is told it missed and never run (m1). `None`: the words answer no card, so the session's
    /// own prompt (if any) is tried as for anybody else.
    async fn answer_owner_approval(&self, row: &Row) -> Result<Option<PromptReply>, MessageError> {
        let owner = self.owner().await?;
        let is_owner = row
            .requester(owner.as_deref())
            .is_some_and(|requester| rank(&requester, owner.as_deref()) == 3);
        if !is_owner || matches!(row.sender(), Sender::Webhook(_)) {
            return Ok(None);
        }
        if self.sessions.load(&row.session).await?.kind != SessionKind::Owner {
            return Ok(None);
        }
        let (mut open, stale) = self.owner_approvals().await?;
        if open.is_empty() && !stale {
            return Ok(None);
        }
        if let Some(own) = self.own_question(row).await? {
            if !open
                .iter()
                .any(|card| card.leader.session == own.leader.session)
            {
                open.push(own);
            }
        }
        let said = row.text.trim();
        let (named, words) = match said.strip_prefix('#') {
            Some(rest) => {
                let (tag, words) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                (Some(tag.to_ascii_lowercase()), words.trim())
            }
            None => (None, said),
        };
        // A tag that names no open question is not an answer: `#` starts ordinary words too.
        if let Some(tag) = &named {
            if !open.iter().any(|question| question.tag() == *tag) {
                return Ok(None);
            }
        }
        let fits: Vec<_> = open
            .iter()
            .filter(|question| named.as_deref().is_none_or(|tag| question.tag() == tag))
            .filter_map(|question| {
                super::pane_prompt::answer_of(&question.prompt, words)
                    .map(|answer| (question, answer))
            })
            .collect();
        let origin = row.origin()?;
        match fits.as_slice() {
            [] if named.is_none() => {
                if stale && bare_answer(words) {
                    self.missed_answer(row, &origin).await?;
                    return Ok(Some(PromptReply::Answered));
                }
                Ok(None)
            }
            [(question, _)] if !question.card => {
                // His own session's question that is no card: answered by the rules of any
                // answer there, with the words after the tag.
                let lock = self.step_lock(&row.session);
                let _held = lock.lock().await;
                Ok(Some(self.answer_own_prompt(row, words).await?))
            }
            [(question, answer)] => {
                let OpenQuestion {
                    leader,
                    pane,
                    prompt,
                    ..
                } = question;
                let lock = self.step_lock(&leader.session);
                let _held = lock.lock().await;
                let host = Arc::clone(self.sessions.launcher().host());
                if let Err(error) = host
                    .answer(pane, prompt, answer.clone(), &row.request_id)
                    .await
                {
                    tracing::warn!(%error, request = %row.request_id, "the owner's approval did not reach its prompt");
                    self.missed_answer(row, &origin).await?;
                    return Ok(Some(PromptReply::Answered));
                }
                sqlx::query(&format!(
                    "UPDATE supervisor_messages
                        SET joined = ?, state = 'typed', handed_text = NULL, typed_at = {NOW}, detail = NULL
                      WHERE request_id = ? AND state = 'accepted'"
                ))
                .bind(&leader.request_id)
                .bind(&row.request_id)
                .execute(&self.pool)
                .await?;
                sqlx::query("UPDATE supervisor_messages SET owner_wait = ? WHERE request_id = ? AND owner_wait = ?")
                    .bind(format!("{OWNER_CARD_DONE}{}", prompt.id))
                    .bind(&leader.request_id)
                    .bind(owner_card_mark(&prompt.id))
                    .execute(&self.pool)
                    .await?;
                self.obligation_question(leader, false).await;
                Ok(Some(PromptReply::Answered))
            }
            _ => {
                let mut ask = crate::locale::text(
                    "어느 질문에 대한 답인지 알 수 없습니다. 이 답은 실행하지 않았습니다. 태그를 붙여 다시 답해 주세요 (예: #태그 1):",
                    "It is unclear which question this answers, so it was not run. Answer again with its tag (for example #tag 1):",
                );
                for question in &open {
                    ask.push_str(&format!(
                        "\n#{} {}",
                        question.tag(),
                        question.prompt.question
                    ));
                }
                self.tell_sender(row, &origin, &ask).await?;
                self.cancel_answer(row).await?;
                Ok(Some(PromptReply::Answered))
            }
        }
    }

    /// Tells the sender of `row` that the question changed or closed before the answer reached
    /// it, and cancels `row`: an answer is never run later as an order of its own.
    async fn missed_answer(&self, row: &Row, origin: &Origin) -> Result<(), MessageError> {
        self.tell_sender(row, origin, &crate::locale::text(
            "답이 닿기 전에 질문이 바뀌었거나 닫혔습니다. 이 답은 실행하지 않았습니다. 지금 열린 질문을 보고 다시 답해 주세요.",
            "The question changed or closed before your answer reached it; the answer was not run. Look at the open question and answer again.",
        ))
        .await?;
        self.cancel_answer(row).await
    }

    async fn cancel_answer(&self, row: &Row) -> Result<(), MessageError> {
        sqlx::query(
            "UPDATE supervisor_messages SET state = 'cancelled' WHERE request_id = ? AND state = 'accepted'",
        )
        .bind(&row.request_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Notes `words` on `row` and posts them to its messenger conversation, if it came from one.
    async fn tell_sender(
        &self,
        row: &Row,
        origin: &Origin,
        words: &str,
    ) -> Result<(), MessageError> {
        self.note(&row.request_id, words).await?;
        if let Reply::Messenger { session } = &origin.reply {
            let mut conn = self.pool.acquire().await?;
            let queued = crate::chat::reply::enqueue_reply(&mut conn, session, words)
                .await
                .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
            drop(conn);
            if let Some(id) = queued {
                crate::chat::reply::post_queued(&self.pool, id, session).await;
            }
        }
        Ok(())
    }

    /// [`Self::join_running`] once `row` may start. It is composed like every turn (the hub's
    /// block naming its request id, the owner's clock), so its chat row and context hold.
    async fn type_into(
        &self,
        leader: &Row,
        row: &Row,
        pane: &str,
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let conversation = self
            .block_conversation(pane, session.conversation.as_deref())
            .await?;
        let words = self
            .close_named(row, session.kind, row.text.clone())
            .await?;
        let text = format!("{}\n{words}", owner_clock_line(chrono::Utc::now()));
        let composed = pane_context::compose(
            &self.pool,
            self.fleet.as_deref(),
            PaneMessage {
                conversation: &conversation,
                kind: session.kind.instructions(),
                message: &text,
                request_id: &row.request_id,
                compaction: Compaction::Unobservable,
            },
        )
        .await
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let joined = sqlx::query(
            "UPDATE supervisor_messages SET joined = ?, state = 'handed', handed_text = ?, detail = NULL
              WHERE request_id = ? AND state = 'accepted'",
        )
        .bind(&leader.request_id)
        .bind(&composed.text)
        .bind(&row.request_id)
        .execute(&mut *tx)
        .await?;
        if joined.rows_affected() == 0 {
            return Ok(());
        }
        held_work::confirm(&mut *tx, &row.request_id)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        tx.commit().await?;
        self.progress(&row.request_id).await?;
        let handover = self
            .sessions
            .launcher()
            .host()
            .steer(
                pane,
                &row.request_id,
                &composed.text,
                session.conversation.as_deref(),
            )
            .await;
        if matches!(handover, Handover::Typed | Handover::Queued { .. }) {
            pane_context::commit(&self.pool, &composed)
                .await
                .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        }
        self.after_steer(&row.request_id, handover).await
    }

    async fn after_steer(&self, request_id: &str, handover: Handover) -> Result<(), MessageError> {
        match handover {
            Handover::Typed => {
                sqlx::query(&format!(
                    "UPDATE supervisor_messages SET state = 'typed', typed_at = {NOW}
                      WHERE request_id = ? AND state = 'handed'"
                ))
                .bind(request_id)
                .execute(&self.pool)
                .await?;
                self.progress(request_id).await
            }
            Handover::Queued { reason } => self.note(request_id, &reason).await,
            Handover::Refused { code, message } if code == "REQUEST_CONFLICT" => {
                // The daemon already holds a send under this request id; resetting to `accepted`
                // would regenerate the context block and conflict forever.
                self.settle_alone(request_id, &format!("{code}: {message}"))
                    .await
            }
            Handover::Refused { code, message } => {
                // Nothing was typed: it waits as a message of its own.
                sqlx::query(
                    "UPDATE supervisor_messages
                        SET joined = NULL, state = 'accepted', handed_text = NULL, detail = ?
                      WHERE request_id = ? AND state = 'handed'",
                )
                .bind(format!("{code}: {message}"))
                .bind(request_id)
                .execute(&self.pool)
                .await?;
                self.reopen(request_id).await
            }
            Handover::Unknown { code, message } => {
                self.settle_alone(request_id, &format!("{code}: {message}"))
                    .await
            }
        }
    }

    /// The steered messages of `leader`, oldest first. A reply that answered its open prompt
    /// carries no handed text and is not one: the turn's result stays the leader's.
    async fn steered(&self, leader: &Row) -> Result<Vec<Row>, MessageError> {
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE joined = ? AND state IN ('handed', 'typed') AND sender_kind != 'internal'
                AND handed_text IS NOT NULL
              ORDER BY seq"
        ))
        .bind(&leader.request_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Follows a turn other messages were steered into. The agent records a steered message as a
    /// row of its own, so the turn's answer is read by the newest steered request id. A leader
    /// that finished before the agent took the steer keeps its own answer, and the steered
    /// messages become the next turn.
    async fn follow_steered(
        &self,
        leader: &Row,
        steered: Vec<Row>,
        pane: &str,
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let host = Arc::clone(self.sessions.launcher().host());
        for row in steered
            .iter()
            .filter(|row| row.state() == MessageState::Handed)
        {
            let handed = row.handed_text.clone().unwrap_or_else(|| row.text.clone());
            let handover = host
                .steer(
                    pane,
                    &row.request_id,
                    &handed,
                    session.conversation.as_deref(),
                )
                .await;
            self.after_steer(&row.request_id, handover).await?;
        }
        let steered = self.steered(leader).await?;
        let Some(newest) = steered
            .iter()
            .rev()
            .find(|row| row.state() == MessageState::Typed)
        else {
            // Nothing steered was typed: the turn is the leader's alone.
            self.watch(pane, &leader.request_id);
            return match self.reported(&leader.request_id) {
                Some(outcome) => self.conclude(leader, outcome, pane, session).await,
                None => self.check_deadline(leader, pane, session).await,
            };
        };
        let own = match self.reported(&leader.request_id) {
            Some(outcome) => Some(outcome),
            None => host.turn_result(&leader.request_id).await.ok(),
        };
        match own {
            Some(outcome @ TurnOutcome::Finished { .. }) => {
                self.finish_alone_and_promote(leader, outcome, &steered, session)
                    .await
            }
            Some(outcome @ (TurnOutcome::Stopped | TurnOutcome::PaneGone)) => {
                self.conclude(leader, outcome, pane, session).await
            }
            _ => match self.reported(&newest.request_id) {
                Some(outcome) => self.conclude(leader, outcome, pane, session).await,
                None => {
                    self.watch(pane, &newest.request_id);
                    self.check_deadline(leader, pane, session).await
                }
            },
        }
    }

    /// Settles `leader` with its own answer and makes the first message steered at it the next
    /// turn, the others joined to that one.
    async fn finish_alone_and_promote(
        &self,
        leader: &Row,
        outcome: TurnOutcome,
        steered: &[Row],
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let Some(next) = steered.first() else {
            return Ok(());
        };
        let end = end_of(&outcome);
        self.settle_promoting(leader, outcome, end, Some(&session.current.agent), steered)
            .await?;
        if next.state() == MessageState::Typed {
            let owner = self.owner().await?;
            if let Some(requester) = next.requester(owner.as_deref()) {
                self.open(next, requester, false).await?;
            }
        }
        Ok(())
    }

    /// The result the watcher of `request_id` reported, taken once.
    fn reported(&self, request_id: &str) -> Option<TurnOutcome> {
        self.outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id)
    }

    /// Settles the open turn of `leader` with the result its pane reported.
    async fn conclude(
        &self,
        leader: &Row,
        outcome: TurnOutcome,
        pane: &str,
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let end = end_of(&outcome);
        if matches!(outcome, TurnOutcome::PaneGone) {
            self.sessions.launcher().pane_gone(pane);
        }
        self.settle(leader, outcome, end, Some(&session.current.agent))
            .await
    }

    /// Stops the running turn of `session`. The owner and the turn's requester may, and in a shared
    /// channel everybody who talks there, as its turns have the channel's rights whoever spoke.
    /// Returns the request id of the turn it stopped, `None` when none runs.
    ///
    /// What the user gets: Stop ends the turn and every program running in this conversation's
    /// own hub pane, including a command the turn left in the background and a dev server an
    /// earlier turn started there, and keeps the conversation; programs in his own panes, in
    /// workers' and in jobs' panes keep running.
    pub async fn stop(&self, session: &str, by: &SenderIn) -> Result<Option<String>, MessageError> {
        let lock = self.step_lock(session);
        let _held = lock.lock().await;
        self.stop_locked(session, by, false).await
    }

    /// Whether `principal` talks in `session`: a message of theirs, as a person, is stored there.
    async fn talks_in(&self, session: &str, principal: &str) -> Result<bool, MessageError> {
        let talks: i64 = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM supervisor_messages
                WHERE session = ? AND sender_kind IN ('owner', 'person') AND sender = ?)",
        )
        .bind(session)
        .bind(principal)
        .fetch_one(&self.pool)
        .await?;
        Ok(talks != 0)
    }

    /// [`Self::stop`] under the session's step lock, held by the caller. Stop means the turn
    /// ends: the agent's own interrupt key first (its launch profile's), a wait of up to
    /// [`STOP_SETTLE_WAIT`] for the turn to settle, and then the session's process is ended and
    /// started again resuming its conversation ([`Self::end_stopped_turn`]), which ends every
    /// process the pane runs and keeps the conversation. The
    /// message reads "stopping" until then and is settled as stopped; a late answer of the turn is
    /// never posted as its answer. A pane that is closed right after (`pane_closes`) is settled at
    /// once.
    async fn stop_locked(
        &self,
        session: &str,
        by: &SenderIn,
        pane_closes: bool,
    ) -> Result<Option<String>, MessageError> {
        let owner = self.owner().await?;
        // Stop also ends the resumes still to come: the owner's all of the session's, anyone
        // else's only those of their own messages.
        if let SenderIn::Person(principal) = by {
            resume::cancel(
                &self.pool,
                session,
                principal,
                owner.as_deref() == Some(principal.as_str()),
            )
            .await?;
        }
        let Some(leader) = self.leader(session).await? else {
            return Ok(None);
        };
        let row = self.sessions.load(session).await?;
        let allowed = match by {
            SenderIn::Person(principal) => {
                owner.as_deref() == Some(principal.as_str())
                    || (leader.sender_kind != "internal" && leader.sender == *principal)
                    || (row.kind == SessionKind::Channel
                        && self.talks_in(session, principal).await?)
            }
            SenderIn::Webhook(_) | SenderIn::Internal { .. } => false,
        };
        if !allowed {
            return Err(MessageError::new(
                STOP_NOT_ALLOWED,
                "only the owner, the person whose turn runs and the people of its channel may stop it",
            ));
        }
        let mut outcome = TurnOutcome::Stopped;
        if let Some(pane) = &row.pane {
            let host = self.sessions.launcher().host();
            // A failed interrupt is keys that did not work: the stop goes on to the restart (or,
            // for a session the owner stops, to the close), never back to the owner as an error.
            let keyed = match host.interrupt(pane, &leader.request_id).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, session, "a stop's interrupt failed; the pane is restarted");
                    false
                }
            };
            if !pane_closes {
                sqlx::query(&format!(
                    "UPDATE supervisor_messages SET stopping_at = {NOW} WHERE request_id = ?"
                ))
                .bind(&leader.request_id)
                .execute(&self.pool)
                .await?;
                match self
                    .end_stopped_turn(session, pane, &leader.request_id, keyed)
                    .await
                {
                    Ok(ended) => outcome = ended,
                    Err(error) => {
                        // Not stopped after all: the row must not read "stopping" for ever.
                        sqlx::query(
                            "UPDATE supervisor_messages SET stopping_at = NULL WHERE request_id = ?",
                        )
                        .bind(&leader.request_id)
                        .execute(&self.pool)
                        .await?;
                        return Err(error);
                    }
                }
            }
        }
        self.tools().stop(session).await?;
        match (outcome, &row.pane) {
            (
                outcome @ (TurnOutcome::Finished { .. }
                | TurnOutcome::Failed { .. }
                | TurnOutcome::PaneGone),
                Some(pane),
            ) => {
                self.conclude(&leader, outcome, pane, &row).await?;
            }
            _ => {
                self.settle(&leader, TurnOutcome::Stopped, TurnEnd::Stopped, None)
                    .await?;
            }
        }
        self.wake.notify_one();
        Ok(Some(leader.request_id))
    }

    /// The owner's stop of a whole session (the sidebar's Stop supervisor): its running turn is
    /// stopped as by [`Self::stop`], its pane closes and it stays stopped until he starts it
    /// ([`Self::start_session`]) or sends it a message.
    pub async fn stop_session(&self, session: &str, by: &SenderIn) -> Result<(), MessageError> {
        self.only_owner(by).await?;
        // One lock across both: no step may hand the next message to the pane between the stop
        // of its turn and the close of its pane.
        let lock = self.step_lock(session);
        let _held = lock.lock().await;
        self.stop_locked(session, by, true).await?;
        self.sessions.stop(session).await?;
        Ok(())
    }

    /// Ends a stopped turn in `pane`: the keys' result once they ended it within the wait, and
    /// always a fresh process resuming the conversation, closed as a stop.
    ///
    /// The rule (B-B1): Stop ends everything that runs in the hub's own pane of the session, the
    /// stopped turn and whatever it or an earlier turn left running there (a background command,
    /// a monitor, a dev server); the conversation is kept. It never touches the owner's own panes,
    /// nor workers' and jobs' panes (their own Stop closes them, [`super::run_queue`]). Neither
    /// the agent's self-report nor the hub can tell which turn started a process (maho and claude
    /// report idle at the end of a turn whatever runs on), so a narrower rule would leave work
    /// running after Stop; work meant to outlive a turn belongs in a job or the owner's pane.
    async fn end_stopped_turn(
        &self,
        session: &str,
        pane: &str,
        request_id: &str,
        keyed: bool,
    ) -> Result<TurnOutcome, MessageError> {
        let mut outcome = TurnOutcome::Stopped;
        if keyed {
            let host = self.sessions.launcher().host();
            match host.wait_result(pane, request_id, STOP_SETTLE_WAIT).await {
                Ok(TurnOutcome::Running) => {}
                Ok(ended) => outcome = ended,
                Err(error) => {
                    tracing::warn!(%error, session, "a stopped turn could not be read; the pane is restarted")
                }
            }
        }
        let restart = Demand {
            idle: true,
            fresh_process: true,
            start: false,
            stop: true,
        };
        self.sessions.ensure(session, restart).await?;
        Ok(outcome)
    }

    /// The owner's "stop everything" for the supervisor sessions: every running turn gets the
    /// single Stop ([`Self::stop`]), so its pane ends what the turn started. Returns how many it
    /// stopped and what it could not stop.
    pub async fn stop_every_turn(&self) -> (usize, Vec<String>) {
        let sessions: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(
            "SELECT DISTINCT session FROM supervisor_messages
              WHERE state = 'typed' AND joined IS NULL",
        )
        .fetch_all(&self.pool)
        .await;
        let sessions = match sessions {
            Ok(sessions) => sessions,
            Err(error) => return (0, vec![format!("supervisor sessions: {error}")]),
        };
        let owner = match self.owner().await {
            Ok(Some(owner)) => owner,
            Ok(None) if sessions.is_empty() => return (0, Vec::new()),
            Ok(None) => {
                return (
                    0,
                    vec!["supervisor sessions: no owner to stop them as".to_owned()],
                )
            }
            Err(error) => return (0, vec![format!("supervisor sessions: {}", error.message)]),
        };
        let by = &SenderIn::Person(owner);
        // All at once: each stop may wait for its pane, and one slow pane must not hold the rest.
        let results = futures_util::future::join_all(
            sessions
                .iter()
                .map(|session| async move { (session, self.stop(session, by).await) }),
        )
        .await;
        let mut stopped = 0;
        let mut failed = Vec::new();
        for (session, result) in results {
            match result {
                Ok(Some(_)) => stopped += 1,
                Ok(None) => {}
                Err(error) => failed.push(format!("session {session}: {}", error.message)),
            }
        }
        (stopped, failed)
    }

    /// The owner's start of a session he stopped.
    pub async fn start_session(
        &self,
        session: &str,
        by: &SenderIn,
    ) -> Result<LivePane, MessageError> {
        self.only_owner(by).await?;
        let lock = self.step_lock(session);
        let _held = lock.lock().await;
        let live = self.sessions.start(session).await?;
        self.wake.notify_one();
        Ok(live)
    }

    async fn only_owner(&self, by: &SenderIn) -> Result<(), MessageError> {
        let owner = self.owner().await?;
        match by {
            SenderIn::Person(principal) if owner.as_deref() == Some(principal.as_str()) => Ok(()),
            _ => Err(MessageError::new(
                STOP_NOT_ALLOWED,
                "only the owner stops or starts a supervisor session",
            )),
        }
    }

    /// Settles what a previous hub left open: a turn the daemon still runs is reopened, one that
    /// ended is settled. Run once after [`super::pane_tools::install`] closed the turns as unknown.
    pub async fn reconcile(&self) -> Result<Reconciled, MessageError> {
        let typed: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE state = 'typed' AND joined IS NULL ORDER BY seq"
        ))
        .fetch_all(&self.pool)
        .await?;
        let mut reconciled = Reconciled::default();
        let owner = self.owner().await?;
        for row in typed {
            let host = self.sessions.launcher().host();
            match host.turn_result(&row.request_id).await? {
                TurnOutcome::Running => {
                    let Some(requester) = row.requester(owner.as_deref()) else {
                        self.settle(
                            &row,
                            TurnOutcome::Unknown {
                                reason: Some("no owner is set to run it for".to_owned()),
                            },
                            TurnEnd::Unknown,
                            None,
                        )
                        .await?;
                        reconciled.settled.push(row.request_id);
                        continue;
                    };
                    self.open(&row, requester, true).await?;
                    reconciled.resumed.push(row.request_id);
                }
                outcome => {
                    let end = end_of(&outcome);
                    self.settle(&row, outcome, end, None).await?;
                    reconciled.settled.push(row.request_id);
                }
            }
        }
        self.wake.notify_one();
        Ok(reconciled)
    }

    /// Runs the hand-over until the task is aborted (the end of the hub generation). Every step
    /// is stored before the next, so an abort is a crash [`Self::reconcile`] recovers from.
    pub async fn run(self: Arc<Self>) {
        loop {
            if let Err(error) = self.tick().await {
                tracing::warn!(%error, "the supervisor messages were not read; tried again");
            }
            if let Err(error) = self.park_idle(IDLE_PARK).await {
                tracing::warn!(%error, "idle supervisor panes were not looked at; tried again");
            }
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
    }

    /// One pass over every session with an open message or an unposted reply.
    pub async fn tick(&self) -> Result<(), MessageError> {
        if let Err(error) = self.release_resumes().await {
            tracing::warn!(%error, "the due resumes of failed messages were not released; tried again");
        }
        self.settle_fallbacks().await;
        if let Err(error) = self.open_missing_obligations().await {
            tracing::warn!(%error, "missing owner answer obligations were not opened; tried again");
        }
        let sessions: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT session FROM supervisor_messages
              WHERE state IN ('accepted', 'handed', 'typed') OR post_state = 'pending'",
        )
        .fetch_all(&self.pool)
        .await?;
        for session in sessions {
            if let Err(error) = self.step(&session).await {
                tracing::warn!(session, %error, "a supervisor session's messages did not move; tried again");
            }
        }
        self.deliver_later_answers().await
    }

    /// Closes the pane of `session` when it has nothing to do: no message of it is accepted,
    /// handed or typed (so no turn runs and no question waits in it). Its conversation is kept and
    /// its next message resumes it. Taken under the session's step lock, so no message is handed
    /// over while the pane closes. Returns whether a pane was closed; an owner session is never
    /// parked.
    pub async fn park(&self, session: &str) -> Result<bool, MessageError> {
        let lock = self.step_lock(session);
        let _held = lock.lock().await;
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_messages
              WHERE session = ? AND state IN ('accepted', 'handed', 'typed')",
        )
        .bind(session)
        .fetch_one(&self.pool)
        .await?;
        if open > 0 {
            return Ok(false);
        }
        self.sessions
            .park(session)
            .await
            .map_err(|error| MessageError::new(&error.code, error.message))
    }

    /// Parks every live channel, person and webhook pane whose last message arrived or settled
    /// more than `older_than` ago (or, without any message, that has not changed for that long).
    /// Returns the parked sessions.
    pub async fn park_idle(&self, older_than: Duration) -> Result<Vec<String>, MessageError> {
        let cutoff = chrono::Utc::now()
            - chrono::Duration::from_std(older_than).unwrap_or(chrono::Duration::zero());
        let idle: Vec<String> = sqlx::query_scalar(
            "SELECT s.session FROM supervisor_pane_sessions s
              WHERE s.kind IN ('channel', 'person', 'webhook') AND s.state = 'live'
                AND s.pane IS NOT NULL
                AND COALESCE(
                      (SELECT MAX(CAST(strftime('%s', COALESCE(m.settled_at, m.accepted_at))
                                       AS INTEGER))
                         FROM supervisor_messages m WHERE m.session = s.session),
                      CAST(strftime('%s', s.updated_at) AS INTEGER)) < ?",
        )
        // Every stored time is compared as whole Unix seconds, whatever text form it has.
        .bind(cutoff.timestamp())
        .fetch_all(&self.pool)
        .await?;
        let mut parked = Vec::new();
        for session in idle {
            if self.park(&session).await? {
                parked.push(session);
            }
        }
        if !parked.is_empty() {
            tracing::info!(sessions = ?parked, "closed idle supervisor panes; their next message resumes them");
        }
        Ok(parked)
    }

    fn step_lock(&self, session: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut steps = self.steps.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(steps.entry(session.to_owned()).or_default())
    }

    async fn step(&self, session: &str) -> Result<(), MessageError> {
        let lock = self.step_lock(session);
        let _held = lock.lock().await;
        self.deliver_pending(session).await?;
        if let Some(leader) = self.leader(session).await? {
            self.follow(&leader).await?;
            // A turn that just ended lets the queued message start now (C1-09), not at the next
            // wake. A refused hand-over stays queued and is not offered again in the same step.
            let ended = self.row(&leader.request_id).await?.is_some_and(|row| {
                !matches!(
                    row.state(),
                    MessageState::Accepted | MessageState::Handed | MessageState::Typed
                )
            });
            if !ended {
                return Ok(());
            }
            self.deliver_pending(session).await?;
            if self.leader(session).await?.is_some() {
                return Ok(());
            }
        }
        // A computer that lost the supervisor lease starts nothing: what waits here stays.
        if !crate::holder::is_holder_now() {
            return Ok(());
        }
        let Some(next) = self.next(session).await? else {
            return Ok(());
        };
        self.hand(&next).await
    }

    /// The message whose turn is open in `session`: handed or typed, not joined to another.
    async fn leader(&self, session: &str) -> Result<Option<Row>, MessageError> {
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE session = ? AND state IN ('handed', 'typed') AND joined IS NULL
              ORDER BY seq LIMIT 1"
        ))
        .bind(session)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The next message of `session` to hand over: arrival order, internal ones last and only
    /// while no owner message waits anywhere.
    async fn next(&self, session: &str) -> Result<Option<Row>, MessageError> {
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE session = ? AND state = 'accepted' AND joined IS NULL
                AND (sender_kind != 'internal' OR NOT EXISTS (
                     SELECT 1 FROM supervisor_messages
                      WHERE state = 'accepted' AND sender_kind = 'owner'))
              ORDER BY sender_kind = 'internal', seq LIMIT 1"
        ))
        .bind(session)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Whether `next` must not share its pane's process with the turn that process ran last.
    /// Never in a shared channel: everybody there, the owner included, has the channel's rights,
    /// so whoever speaks next has no more than whoever spoke before. Elsewhere a turn of more
    /// rights ([`rank`]) than that one gets a fresh process; a turn that answered hub events or
    /// quoted words had no owner authority, whoever it ran for, so it ranks 0, below every
    /// person's, and whether it left a process behind cannot be known (its agent's own shell is
    /// not watched). Only while the pane that ran that turn still runs: once it was replaced, for
    /// this message or for any other reason, nothing of that turn is left, so a restart is never
    /// demanded twice.
    async fn needs_fresh_process(
        &self,
        next: &Row,
        requester: &Requester,
        owner: Option<&str>,
    ) -> Result<bool, MessageError> {
        let session = self.sessions.load(&next.session).await?;
        if session.kind == SessionKind::Channel {
            return Ok(false);
        }
        let Some(pane) = session.pane else {
            return Ok(false);
        };
        let last: Option<(String, String, bool, Option<String>)> = sqlx::query_as(
            "SELECT requester_kind, requester, hub_event, pane FROM supervisor_pane_turns
              WHERE session = ? ORDER BY opened_at DESC, rowid DESC LIMIT 1",
        )
        .bind(&next.session)
        .fetch_optional(&self.pool)
        .await?;
        let Some((kind, principal, hub_event, ran_in)) = last else {
            return Ok(false);
        };
        if ran_in.as_deref() != Some(pane.as_str()) {
            return Ok(false);
        }
        let own = if matches!(next.sender(), Sender::Internal(_)) || next.quoted {
            0
        } else {
            rank(requester, owner)
        };
        let last = if hub_event {
            0
        } else {
            let ran_for = match kind.as_str() {
                "webhook" => Requester::Webhook(principal),
                _ => Requester::Person(principal),
            };
            rank(&ran_for, owner)
        };
        Ok(own > last)
    }

    /// Hands `next` (and the internal messages of its goal) to its session's pane.
    async fn hand(&self, next: &Row) -> Result<(), MessageError> {
        let (owner, owner_reason) = self.owner_checked().await?;
        let Some(requester) = next.requester(owner.as_deref()) else {
            // An internal message of the owner's own work waits while no single owner is set;
            // record the reason once on the row so it never waits silently, and hand it over as
            // soon as one owner exists again.
            if let Some(reason) = owner_reason {
                if next.detail.as_deref() != Some(reason.as_str()) {
                    self.note(&next.request_id, &reason).await?;
                }
            }
            return Ok(());
        };
        let fresh_process = self
            .needs_fresh_process(next, &requester, owner.as_deref())
            .await?;
        match self.admit(next).await? {
            Admission::Start => {}
            Admission::Taken => return Ok(()),
            Admission::Held(why) => return self.note(&next.request_id, &held_words(&why)).await,
            Admission::Refused(why) => return self.refuse(next, &why).await,
        }
        let handed = self.hand_started(next, requester, fresh_process).await;
        // A claim the hand-over did not confirm is given back, so the next step asks again.
        if let Err(error) = held_work::release(&self.pool, &next.request_id, &self.claimant).await {
            tracing::warn!(%error, request = %next.request_id, "a message's start claim was not given back");
        }
        handed
    }

    /// Asks once, right before `next` is handed over, whether it may start: what a person or
    /// webhook sent is refused with the reason, hub-made work is held until it may.
    async fn admit(&self, next: &Row) -> Result<Admission, MessageError> {
        let harness = self.sessions.load(&next.session).await?.wanted.agent;
        let origin = if next.sender_kind == "internal" {
            held_work::Origin::Internal
        } else {
            held_work::Origin::Person
        };
        let work = held_work::Work {
            request_id: &next.request_id,
            goal_id: next.batch_key.as_deref(),
            harness: &harness,
            origin,
            claimant: &self.claimant,
        };
        held_work::admit(&self.pool, self.sessions.owner_session(), work)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))
    }

    /// Fails `next`, which may not start, telling its sender why. A messenger guest's message
    /// is also told to the owner once a day for its chat: nothing answers it later.
    async fn refuse(&self, next: &Row, why: &str) -> Result<(), MessageError> {
        if let (
            Sender::Person(_),
            Ok(Origin {
                reply: Reply::Messenger { session },
                ..
            }),
        ) = (next.sender(), next.origin())
        {
            if let Err(error) =
                crate::spend_guard::tell_chat_unanswered(&self.pool, &session, why).await
            {
                tracing::warn!(%error, "the owner is not told of an unanswered message");
            }
        }
        self.settle(
            next,
            TurnOutcome::Failed {
                code: MESSAGE_HELD.to_owned(),
                message: held_words(why),
            },
            TurnEnd::Failed,
            None,
        )
        .await
    }

    /// [`Self::hand`] once `next` may start.
    async fn hand_started(
        &self,
        next: &Row,
        requester: Requester,
        fresh_process: bool,
    ) -> Result<(), MessageError> {
        let live = match self
            .sessions
            .ensure(
                &next.session,
                Demand {
                    idle: true,
                    fresh_process,
                    start: next.sender_kind == "owner",
                    stop: false,
                },
            )
            .await
        {
            Ok(live) => live,
            Err(error) if error.code == SESSION_STOPPED => {
                // Only the owner's Start or his own message starts a stopped session: anyone
                // else's message waits, and its sender is told once.
                self.note(&next.request_id, &error.to_string()).await?;
                self.tell_stopped(next).await?;
                return Ok(());
            }
            Err(error) if error.is_transient() => {
                self.note(&next.request_id, &error.to_string()).await?;
                return Ok(());
            }
            Err(error) => {
                self.settle(
                    next,
                    TurnOutcome::Failed {
                        code: error.code.clone(),
                        message: error.message.clone(),
                    },
                    TurnEnd::Failed,
                    None,
                )
                .await?;
                return Ok(());
            }
        };
        let batch = self.batch(next).await?;
        let words = std::iter::once(next.text.as_str())
            .chain(batch.iter().map(|row| row.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n\n");
        let words = self.close_named(next, live.kind, words).await?;
        // The owner's clock heads every turn, as on origin/main, so "tomorrow" means his tomorrow.
        let text = format!("{}\n{words}", owner_clock_line(chrono::Utc::now()));
        let request_ids = std::iter::once(next.request_id.as_str())
            .chain(batch.iter().map(|row| row.request_id.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        let reading = self.sessions.launcher().host().read(&live.pane).await?;
        let compaction = match reading.and_then(|reading| reading.compaction) {
            Some(mark) => Compaction::Marked(mark),
            None => Compaction::Unobservable,
        };
        let conversation = self
            .block_conversation(&live.pane, live.conversation.as_deref())
            .await?;
        let composed = pane_context::compose(
            &self.pool,
            self.fleet.as_deref(),
            PaneMessage {
                conversation: &conversation,
                kind: live.kind.instructions(),
                message: &text,
                request_id: &request_ids,
                compaction,
            },
        )
        .await
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE supervisor_messages SET state = 'handed', handed_text = ?, detail = NULL
              WHERE request_id = ? AND state = 'accepted'",
        )
        .bind(&composed.text)
        .bind(&next.request_id)
        .execute(&mut *tx)
        .await?;
        held_work::confirm(&mut *tx, &next.request_id)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        for row in &batch {
            sqlx::query(
                "UPDATE supervisor_messages SET state = 'handed', joined = ?
                  WHERE request_id = ? AND state = 'accepted'",
            )
            .bind(&next.request_id)
            .bind(&row.request_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.progress(&next.request_id).await?;
        let handover = self
            .sessions
            .launcher()
            .host()
            .hand_over(
                &live.pane,
                &next.request_id,
                &composed.text,
                live.conversation.as_deref(),
            )
            .await;
        self.after_handover(next, &live, handover, requester, Some(&composed))
            .await
    }

    /// `words` with what the owner's own messenger words closed in the project records in front,
    /// as on origin/main (the app's conversation does it before it submits).
    async fn close_named(
        &self,
        row: &Row,
        kind: SessionKind,
        words: String,
    ) -> Result<String, MessageError> {
        let his_own = kind == SessionKind::Owner
            && !row.quoted
            && matches!(row.sender(), Sender::Owner(_))
            && matches!(row.origin()?.reply, Reply::Messenger { .. });
        if !his_own {
            return Ok(words);
        }
        Ok(crate::supervisor::project_record::owner_turn_message(
            &self.pool,
            &row.text,
            &words,
            chrono::Utc::now(),
        )
        .await)
    }

    /// The name the hub's block is recorded under for a message typed into `pane`.
    async fn block_conversation(
        &self,
        pane: &str,
        conversation: Option<&str>,
    ) -> Result<String, MessageError> {
        let Some(conversation) = conversation else {
            return Ok(format!("pane:{pane}"));
        };
        pane_context::adopt(&self.pool, pane, conversation)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        Ok(conversation.to_owned())
    }

    /// The accepted internal messages batched with `next`: those of the same goal reporting to
    /// the same place, so two orders from different threads each answer their own thread.
    async fn batch(&self, next: &Row) -> Result<Vec<Row>, MessageError> {
        let (Some(goal), "internal") = (&next.batch_key, next.sender_kind.as_str()) else {
            return Ok(Vec::new());
        };
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE session = ? AND state = 'accepted' AND joined IS NULL
                AND sender_kind = 'internal' AND batch_key = ? AND origin_address = ?
                AND request_id != ?
              ORDER BY seq"
        ))
        .bind(&next.session)
        .bind(goal)
        .bind(&next.origin_address)
        .bind(&next.request_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// A refused hand-over typed nothing: the message may start again.
    async fn reopen(&self, request_id: &str) -> Result<(), MessageError> {
        held_work::reopen(&self.pool, request_id)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))
    }

    async fn note(&self, request_id: &str, detail: &str) -> Result<(), MessageError> {
        sqlx::query("UPDATE supervisor_messages SET detail = ? WHERE request_id = ?")
            .bind(detail)
            .bind(request_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn after_handover(
        &self,
        leader: &Row,
        live: &LivePane,
        handover: Handover,
        requester: Requester,
        composed: Option<&pane_context::Composed>,
    ) -> Result<(), MessageError> {
        match handover {
            Handover::Typed => {
                // The result is awaited from the hand-over on, not from the next step.
                self.watch(&live.pane, &leader.request_id);
                self.open(leader, requester, false).await?;
                if let Some(composed) = composed {
                    pane_context::commit(&self.pool, composed)
                        .await
                        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
                }
                Ok(())
            }
            Handover::Queued { reason } => self.note(&leader.request_id, &reason).await,
            Handover::Refused { code, message } if code == "REQUEST_CONFLICT" => {
                // The daemon already holds a send under this request id; resetting to `accepted`
                // would regenerate the context block and conflict forever.
                tracing::warn!(
                    session = %live.session,
                    request_id = %leader.request_id,
                    code,
                    message,
                    "a supervisor message conflicted with an existing daemon send; settling as unknown"
                );
                self.settle(
                    leader,
                    TurnOutcome::Unknown {
                        reason: Some(format!("{code}: {message}")),
                    },
                    TurnEnd::Unknown,
                    None,
                )
                .await
            }
            Handover::Refused { code, message } => {
                let mut tx = self.pool.begin().await?;
                sqlx::query(
                    "UPDATE supervisor_messages
                        SET state = 'accepted', handed_text = NULL, detail = ?
                      WHERE request_id = ? AND state = 'handed'",
                )
                .bind(format!("{code}: {message}"))
                .bind(&leader.request_id)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE supervisor_messages SET state = 'accepted', joined = NULL
                      WHERE joined = ? AND state = 'handed'",
                )
                .bind(&leader.request_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                self.reopen(&leader.request_id).await
            }
            Handover::Unknown { code, message } => {
                tracing::warn!(session = %live.session, request_id = %leader.request_id, code, message, "a supervisor message may have been typed; it is not handed over again");
                self.settle(
                    leader,
                    TurnOutcome::Unknown {
                        reason: Some(format!("{code}: {message}")),
                    },
                    TurnEnd::Unknown,
                    None,
                )
                .await
            }
        }
    }

    /// Marks `leader` typed and opens its turn. `resumes` reopens a turn a restart closed. A turn
    /// that was opened before a crash cut off the rest is reopened the same way.
    async fn open(
        &self,
        leader: &Row,
        requester: Requester,
        resumes: bool,
    ) -> Result<(), MessageError> {
        let origin = leader.origin()?;
        let kind = self.sessions.load(&leader.session).await?.kind;
        if kind == SessionKind::Webhook {
            // A webhook session has no tools, so its message opens no turn.
            return self.mark_typed(leader, None).await;
        }
        // A turn of a shared channel has the channel's rights, whoever spoke, the owner included:
        // other people write that session's history.
        let member_only = kind == SessionKind::Channel;
        // Words someone else wrote are no order either (decision 5).
        let hub_event = matches!(leader.sender(), Sender::Internal(_)) || leader.quoted;
        // Work ordered from a messenger chat reports back to that chat and thread (R-2).
        let binding_id = match &origin.reply {
            Reply::Messenger { session } => bind_origin(&self.pool, origin.surface, session).await,
            _ => None,
        };
        let tools = self.tools();
        let mut opened = open_turn(
            &tools,
            member_only,
            OpenTurn {
                session: &leader.session,
                request_id: &leader.request_id,
                requester: requester.clone(),
                adapter: origin.surface,
                text: &leader.text,
                resumes,
                hub_event,
                binding_id: binding_id.clone(),
            },
        )
        .await;
        if !resumes && matches!(&opened, Err(rejection) if rejection.code == PANE_TURN_SEEN) {
            opened = open_turn(
                &tools,
                member_only,
                OpenTurn {
                    session: &leader.session,
                    request_id: &leader.request_id,
                    requester,
                    adapter: origin.surface,
                    text: &leader.text,
                    resumes: true,
                    hub_event,
                    binding_id,
                },
            )
            .await;
        }
        let detail = match opened {
            Ok(_) => None,
            Err(rejection) if rejection.code == PANE_TURN_OPEN => None,
            // The message runs all the same; its tools refuse every call until a turn opens.
            Err(rejection) => {
                tracing::warn!(request_id = %leader.request_id, code = %rejection.code, message = %rejection.message, "a typed supervisor message has no turn");
                Some(format!("{}: {}", rejection.code, rejection.message))
            }
        };
        self.mark_typed(leader, detail).await
    }

    /// Marks `leader` and the internal messages batched with it typed.
    async fn mark_typed(&self, leader: &Row, detail: Option<String>) -> Result<(), MessageError> {
        sqlx::query(&format!(
            "UPDATE supervisor_messages
                SET state = 'typed', typed_at = COALESCE(typed_at, {NOW}), detail = ?
              WHERE (request_id = ? OR (joined = ? AND handed_text IS NULL))
                AND state = 'handed'"
        ))
        .bind(detail)
        .bind(&leader.request_id)
        .bind(&leader.request_id)
        .execute(&self.pool)
        .await?;
        self.obligation_running(leader).await;
        self.progress(&leader.request_id).await
    }

    /// Tells the subscribers where `request_id` stands now. Nobody listening is no loss: a
    /// surface reads the stored message by its request id.
    async fn progress(&self, request_id: &str) -> Result<(), MessageError> {
        let Some(row) = self.row(request_id).await? else {
            return Ok(());
        };
        let event = MessageEvent::Progress(Progress {
            request_id: row.request_id.clone(),
            session: row.session.clone(),
            origin: row.origin()?,
            state: row.state(),
        });
        if self.results.send(event).is_err() {
            tracing::trace!(%request_id, "no surface listens for message progress");
        }
        Ok(())
    }

    /// Moves the open turn of `leader` on: asks again about a handed message, reads the result
    /// of a typed one and watches its pane.
    async fn follow(&self, leader: &Row) -> Result<(), MessageError> {
        let session = self.sessions.load(&leader.session).await?;
        let host = Arc::clone(self.sessions.launcher().host());
        let Some(pane) = session.pane.clone() else {
            return self
                .settle(
                    leader,
                    TurnOutcome::Unknown {
                        reason: Some("its pane is gone".to_owned()),
                    },
                    TurnEnd::PaneExited,
                    None,
                )
                .await;
        };
        let live = LivePane {
            session: session.session.clone(),
            kind: session.kind,
            pane: pane.clone(),
            agent: session.current.agent.clone(),
            conversation: session.conversation.clone(),
            started: false,
        };
        if leader.state() == MessageState::Handed {
            let owner = self.owner().await?;
            let Some(requester) = leader.requester(owner.as_deref()) else {
                return Ok(());
            };
            let handed = leader
                .handed_text
                .clone()
                .unwrap_or_else(|| leader.text.clone());
            let handover = host
                .hand_over(
                    &pane,
                    &leader.request_id,
                    &handed,
                    session.conversation.as_deref(),
                )
                .await;
            return self
                .after_handover(leader, &live, handover, requester, None)
                .await;
        }
        let steered = self.steered(leader).await?;
        if !steered.is_empty() {
            self.tell_owner_wait(leader, &pane, &session).await?;
            return self.follow_steered(leader, steered, &pane, &session).await;
        }
        match self.reported(&leader.request_id) {
            Some(outcome) => self.conclude(leader, outcome, &pane, &session).await,
            None => {
                self.watch(&pane, &leader.request_id);
                self.tell_owner_wait(leader, &pane, &session).await?;
                self.check_deadline(leader, &pane, &session).await
            }
        }
    }

    /// Tells the messenger origin of a message that waits for a session the owner stopped, once,
    /// that the supervisor is stopped. The claim shares `owner_wait` with [`Self::tell_owner_wait`]
    /// under its own marker, so a prompt the restarted pane opens later is still told.
    async fn tell_stopped(&self, next: &Row) -> Result<(), MessageError> {
        if next.owner_wait.as_deref() == Some(STOPPED_TOLD) {
            return Ok(());
        }
        let origin = next.origin()?;
        let Reply::Messenger { session } = &origin.reply else {
            return Ok(());
        };
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE supervisor_messages SET owner_wait = ?
              WHERE request_id = ? AND owner_wait IS NOT ?",
        )
        .bind(STOPPED_TOLD)
        .bind(&next.request_id)
        .bind(STOPPED_TOLD)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(());
        }
        let notice = crate::locale::text(
            "소유자가 슈퍼바이저를 멈춰 두었습니다. 소유자가 다시 시작하면 이 메시지를 이어서 처리합니다.",
            "The owner stopped the supervisor. This message is taken up once the owner starts it again.",
        );
        let queued = crate::chat::reply::enqueue_reply(&mut *tx, session, &notice)
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        tx.commit().await?;
        if let Some(id) = queued {
            crate::chat::reply::post_queued(&self.pool, id, session).await;
        }
        Ok(())
    }

    /// Tells the origin of a channel's, person's or webhook's running turn, once per prompt, that
    /// it waits for the owner: the supervisor never answers its own pane, so only he can. The
    /// notice names no part of the prompt, which may be the owner's private business.
    ///
    /// Q-1: a question the owner's own turn asks, and an ordinary question in any turn, is shown
    /// to the conversation the turn came from as its card instead ([`pane_prompt`]), so a reply
    /// there answers it ([`Self::answer_open_prompt`]). An approval in a turn for someone else
    /// keeps the notice: only the owner gives one.
    async fn tell_owner_wait(
        &self,
        leader: &Row,
        pane: &str,
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let Some(reading) = self.sessions.launcher().host().read(pane).await? else {
            return Ok(());
        };
        // An owner card whose prompt was decided or closed elsewhere is marked done.
        if leader
            .owner_wait
            .as_deref()
            .is_some_and(|wait| wait.starts_with(OWNER_CARD))
            && reading
                .prompt
                .as_ref()
                .map(|open| owner_card_mark(&open.id))
                != leader.owner_wait
        {
            self.close_owner_card(leader).await?;
        }
        if !reading.prompt_open {
            return Ok(());
        }
        let open = reading.prompt.clone();
        // A spend offer goes to the owner in every session, his own too (D-3): a card in the
        // turn's conversation could be answered by a member, and an app turn shows none.
        if let Some(approval) = open.as_ref().filter(|open| {
            offers_spend(open) || (open.approval && session.kind != SessionKind::Owner)
        }) {
            return self.ask_owner(leader, approval, session).await;
        }
        let card = open
            .as_ref()
            .filter(|open| session.kind == SessionKind::Owner || !open.approval)
            .map(super::pane_prompt::OpenPrompt::card);
        if card.is_none() && session.kind == SessionKind::Owner {
            return Ok(());
        }
        let prompt = open
            .map(|open| open.id)
            .or(reading.prompt_id)
            .unwrap_or_else(|| "prompt".to_owned());
        if leader.owner_wait.as_deref() == Some(prompt.as_str()) {
            return Ok(());
        }
        let origin = leader.origin()?;
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE supervisor_messages SET owner_wait = ?
              WHERE request_id = ? AND owner_wait IS NOT ?",
        )
        .bind(&prompt)
        .bind(&leader.request_id)
        .bind(&prompt)
        .execute(&mut *tx)
        .await?;
        let queued = match (&origin.reply, claimed.rows_affected()) {
            (Reply::Messenger { session }, 1) => {
                let notice = card.clone().unwrap_or_else(|| {
                    crate::locale::text(
                        "소유자의 확인을 기다리고 있습니다. 소유자가 답하면 이어서 진행합니다.",
                        "This is waiting for the owner. It goes on once the owner answers.",
                    )
                });
                crate::chat::reply::enqueue_reply(&mut *tx, session, &notice)
                    .await
                    .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?
                    .map(|id| (id, session.clone()))
            }
            _ => None,
        };
        let carded = queued.is_some() && card.is_some();
        tx.commit().await?;
        if carded {
            self.obligation_question(leader, true).await;
        }
        if let Some((id, session)) = queued {
            crate::chat::reply::post_queued(&self.pool, id, &session).await;
        }
        Ok(())
    }

    /// Starts one task that waits for the result of `request_id` through the daemon's events and
    /// wakes the hand-over once it settled. A wait that fails ends the task; the next step starts
    /// another.
    fn watch(&self, pane: &str, request_id: &str) {
        if !self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(request_id.to_owned())
        {
            return;
        }
        let host = Arc::clone(self.sessions.launcher().host());
        let (outcomes, waiting, wake) = (
            Arc::clone(&self.outcomes),
            Arc::clone(&self.waiting),
            Arc::clone(&self.wake),
        );
        let (pane, request_id) = (pane.to_owned(), request_id.to_owned());
        crate::running_bot::spawn(async move {
            // The prompt this watch last woke the step for: only a newly opened one wakes it again,
            // so a running turn costs one read of its own pane per look and no step.
            let mut shown: Option<String> = None;
            loop {
                match host.wait_result(&pane, &request_id, PROMPT_LOOK).await {
                    // A prompt may have opened meanwhile: the next step shows it (Q-1).
                    Ok(TurnOutcome::Running) => {
                        let opened = match host.read(&pane).await {
                            Ok(Some(reading)) if reading.prompt_open => {
                                reading.prompt_id.or_else(|| Some(String::new()))
                            }
                            _ => None,
                        };
                        if opened.is_some() && opened != shown {
                            wake.notify_one();
                        }
                        shown = opened;
                    }
                    Ok(outcome) => {
                        outcomes
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(request_id.clone(), outcome);
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(%request_id, %error, "waiting for a supervisor turn result failed; asked again");
                        break;
                    }
                }
            }
            waiting
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&request_id);
            wake.notify_one();
        });
    }

    /// Ends the turn of `leader` when its pane showed no progress for [`TURN_DEADLINE`]: the
    /// turn is interrupted and settled uncertain with the reason, which its person is told, and the
    /// pane restarted. Progress is what the pane shows changing (its activity, conversation,
    /// compaction); an open question waits for a person and counts as progress, so it is never
    /// cut. Elapsed time alone never ends a turn that keeps changing.
    async fn check_deadline(
        &self,
        leader: &Row,
        pane: &str,
        session: &SessionRow,
    ) -> Result<(), MessageError> {
        let host = Arc::clone(self.sessions.launcher().host());
        let Some(reading) = host.read(pane).await? else {
            return Ok(());
        };
        let mark = if reading.prompt_open {
            // A fresh mark each time: waiting for a person is never a stall.
            uuid::Uuid::new_v4().to_string()
        } else {
            // The agent's own reports and words, not its screen: a spinner repaints forever.
            let (reported_at, last_line) = self.agent_signs(pane).await;
            format!(
                "{:?}|{:?}|{:?}|{:?}|{reported_at:?}|{last_line:?}",
                reading.activity, reading.conversation, reading.prompt_id, reading.compaction
            )
        };
        let now = std::time::Instant::now();
        let deadline = Duration::from_millis(
            self.turn_deadline_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let stalled = {
            let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
            match progress.get(&leader.request_id) {
                Some((seen, since)) if *seen == mark => now.duration_since(*since) >= deadline,
                _ => {
                    progress.insert(leader.request_id.clone(), (mark, now));
                    false
                }
            }
        };
        if !stalled {
            return Ok(());
        }
        tracing::warn!(request = %leader.request_id, session = %session.session, "a supervisor turn showed no progress past its deadline; it is ended and its pane restarted");
        if let Err(error) = host.interrupt(pane, &leader.request_id).await {
            tracing::warn!(%error, request = %leader.request_id, "the stalled turn was not interrupted; its pane is restarted all the same");
        }
        let minutes = deadline.as_secs() / 60;
        let reason = crate::locale::text(
            &format!("{minutes}분 동안 진행이 없어 이 작업을 멈추고 슈퍼바이저를 다시 시작했습니다. 다시 보내 주세요."),
            &format!("This showed no progress for {minutes} minutes, so it was stopped and the supervisor restarted. Please send it again."),
        );
        self.settle(
            leader,
            TurnOutcome::Unknown {
                reason: Some(reason.clone()),
            },
            TurnEnd::Unknown,
            Some(&session.current.agent),
        )
        .await?;
        let restarted = self
            .sessions
            .restart(
                &session.session,
                &reason,
                Demand {
                    idle: true,
                    fresh_process: false,
                    start: false,
                    stop: false,
                },
            )
            .await;
        if let Err(error) = restarted {
            tracing::warn!(%error, session = %session.session, "the stalled supervisor pane was not restarted; the next message starts it");
        }
        Ok(())
    }

    /// When the agent in `pane` last reported (a tool or turn event) and what it last said,
    /// read from the fleet; nothing when there is no fleet or it does not list the pane.
    async fn agent_signs(&self, pane: &str) -> (Option<i64>, Option<String>) {
        let Some(fleet) = &self.fleet else {
            return (None, None);
        };
        let sessions = fleet.list().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "the fleet was not read for a turn's progress");
            Vec::new()
        });
        let id = backend_id(pane);
        sessions
            .into_iter()
            .find(|listed| listed.session_ref.backend_session_id() == id)
            .map_or((None, None), |listed| {
                (listed.agent_reported_at_ms, listed.last_assistant_line)
            })
    }

    /// Settles a steered message alone, whose typing cannot be known.
    async fn settle_alone(&self, request_id: &str, detail: &str) -> Result<(), MessageError> {
        let Some(row) = self.row(request_id).await? else {
            return Ok(());
        };
        let mut tx = self.pool.begin().await?;
        sqlx::query(&format!(
            "UPDATE supervisor_messages SET state = 'uncertain', detail = ?, settled_at = {NOW}
              WHERE request_id = ? AND state IN ('accepted', 'handed', 'typed')"
        ))
        .bind(detail)
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        let mut seen = HashSet::new();
        let asked = parity::asked_again(&mut tx, &row, MessageState::Uncertain).await?;
        let posted = post(
            &mut tx,
            &row,
            MessageState::Uncertain,
            None,
            Some(detail),
            asked.as_deref(),
            &mut seen,
        )
        .await?;
        tx.commit().await?;
        self.after_commit(&row.session, posted.into_iter().collect())
            .await
    }

    /// The messages that wait to be handed over, as `(request id, session, text)`, in arrival order.
    pub async fn waiting(&self) -> Result<Vec<(String, String, String)>, MessageError> {
        Ok(sqlx::query_as(
            "SELECT request_id, session, text FROM supervisor_messages
              WHERE state = 'accepted' ORDER BY seq",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Fails a message that still waits to be handed over, telling its person `detail`: for one
    /// that must not run as it is, such as one naming files this computer does not have. `false`
    /// when it no longer waits.
    pub async fn fail_waiting(&self, request_id: &str, detail: &str) -> Result<bool, MessageError> {
        let Some(row) = self.row(request_id).await? else {
            return Ok(false);
        };
        let lock = self.step_lock(&row.session);
        let _held = lock.lock().await;
        let mut tx = self.pool.begin().await?;
        let failed = sqlx::query(&format!(
            "UPDATE supervisor_messages SET state = 'failed', detail = ?, settled_at = {NOW}
              WHERE request_id = ? AND state = 'accepted'"
        ))
        .bind(detail)
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        if failed.rows_affected() == 0 {
            return Ok(false);
        }
        let mut seen = HashSet::new();
        let asked = parity::asked_again(&mut tx, &row, MessageState::Failed).await?;
        let posted = post(
            &mut tx,
            &row,
            MessageState::Failed,
            None,
            Some(detail),
            asked.as_deref(),
            &mut seen,
        )
        .await?;
        tx.commit().await?;
        self.after_commit(&row.session, posted.into_iter().collect())
            .await?;
        Ok(true)
    }

    /// Ends the turn of `leader` with `outcome`: closes it, stores the result for it and every
    /// message it shares the turn with, queues one reply per origin, settles their questions and
    /// records the usage. Then the replies are posted.
    async fn settle(
        &self,
        leader: &Row,
        outcome: TurnOutcome,
        end: TurnEnd,
        harness: Option<&str>,
    ) -> Result<(), MessageError> {
        self.settle_promoting(leader, outcome, end, harness, &[])
            .await
    }

    /// [`Self::settle`] that, in the same transaction, takes `promoted` (steered messages the
    /// turn never took) out of it: the first becomes the next turn's message, the rest join it.
    async fn settle_promoting(
        &self,
        leader: &Row,
        outcome: TurnOutcome,
        end: TurnEnd,
        harness: Option<&str>,
        promoted: &[Row],
    ) -> Result<(), MessageError> {
        let record = self
            .tools()
            .close_turn(&leader.request_id, end)
            .await?
            .map(|closed| closed.record);
        if leader
            .owner_wait
            .as_deref()
            .is_some_and(|wait| wait.starts_with(OWNER_CARD))
        {
            self.close_owner_card(leader).await?;
        }
        self.progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&leader.request_id);
        let state = match &outcome {
            TurnOutcome::Finished { .. } => MessageState::Finished,
            TurnOutcome::Failed { .. } => MessageState::Failed,
            TurnOutcome::Stopped => MessageState::Cancelled,
            TurnOutcome::Unknown { .. } | TurnOutcome::PaneGone | TurnOutcome::Running => {
                MessageState::Uncertain
            }
        };
        let detail = match &outcome {
            TurnOutcome::Unknown { reason } => reason.clone(),
            TurnOutcome::PaneGone => Some("its pane closed during the turn".to_owned()),
            TurnOutcome::Failed { code, message } => Some(format!("{code}: {message}")),
            _ => None,
        };
        let result_json = serde_json::to_string(&outcome)
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        let session_row = self.sessions.load(&leader.session).await.ok();
        // The agent the turn ran on: what its usage and its spend signals are counted for.
        let harness = match (harness, &session_row) {
            (Some(harness), _) => harness.to_owned(),
            (None, Some(row)) => row.current.agent.clone(),
            (None, None) => String::new(),
        };
        let checked = self.checked(leader, &outcome, record.as_ref()).await;
        let fallback = self
            .fall_back(leader, &outcome, record.as_ref(), session_row.as_ref())
            .await;
        let mut tx = self.pool.begin().await?;
        if let Some((next, rest)) = promoted.split_first() {
            sqlx::query("UPDATE supervisor_messages SET joined = NULL WHERE request_id = ?")
                .bind(&next.request_id)
                .execute(&mut *tx)
                .await?;
            for row in rest {
                sqlx::query("UPDATE supervisor_messages SET joined = ? WHERE request_id = ?")
                    .bind(&next.request_id)
                    .bind(&row.request_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE (request_id = ? OR joined = ?) AND state IN ('accepted', 'handed', 'typed')
              ORDER BY seq"
        ))
        .bind(&leader.request_id)
        .bind(&leader.request_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut seen = HashSet::new();
        let mut posted = Vec::new();
        // Only a turn the pane took spent anything; a message refused or never typed did not.
        let ran = rows
            .iter()
            .any(|row| row.request_id == leader.request_id && row.state() == MessageState::Typed);
        // A failed messenger turn climbs its resume ladder; its reply says when it is tried again.
        let rung = match fallback {
            Some(_) => resume::Rung::None,
            None => resume::record(&mut tx, leader, &outcome, chrono::Utc::now()).await?,
        };
        let shown = checked.apply(match (&outcome, resume::rung_words(rung)) {
            (TurnOutcome::Failed { code, message }, Some(words)) => TurnOutcome::Failed {
                code: code.clone(),
                message: format!("{message} {words}"),
            },
            _ => outcome.clone(),
        });
        for row in &rows {
            // A steered message the pane never took is not part of the turn's outcome.
            let row_state = if row.request_id != leader.request_id
                && row.state() == MessageState::Handed
                && row.sender_kind != "internal"
            {
                MessageState::Uncertain
            } else {
                state
            };
            let row_detail = if row_state == state {
                detail.clone()
            } else {
                Some("it was not typed before the turn ended".to_owned())
            };
            sqlx::query(&format!(
                "UPDATE supervisor_messages
                    SET state = ?, result_json = ?, detail = COALESCE(?, detail),
                        settled_at = {NOW}
                  WHERE request_id = ?"
            ))
            .bind(row_state.as_str())
            .bind(&result_json)
            .bind(&row_detail)
            .bind(&row.request_id)
            .execute(&mut *tx)
            .await?;
            if let Some(fallback) = &fallback {
                parity::passed_on(&mut tx, row, fallback).await?;
            } else {
                let asked = parity::asked_again(&mut tx, row, row_state).await?;
                posted.extend(
                    post(
                        &mut tx,
                        row,
                        row_state,
                        Some(&shown),
                        row_detail.as_deref(),
                        asked.as_deref(),
                        &mut seen,
                    )
                    .await?,
                );
            }
            if row.sender_kind != "internal" {
                let ended = match row_state {
                    MessageState::Finished => TurnEnded::Completed,
                    MessageState::Cancelled => TurnEnded::Stopped,
                    _ => TurnEnded::Cut,
                };
                let origin = row.origin()?;
                questions::settle_turn(&mut tx, origin.surface.as_str(), &row.request_id, ended)
                    .await?;
            }
        }
        // Every turn that ran is counted against the limits, whatever its end: a failed, stopped
        // or uncertain turn spent as well, its tokens unknown (`None`), never zero.
        if ran && !harness.is_empty() {
            let usage = match &outcome {
                TurnOutcome::Finished { usage, .. } => *usage,
                _ => None,
            };
            crate::supervisor::usage_limits::record_turn(
                &mut *tx,
                &leader.request_id,
                leader.batch_key.as_deref(),
                &harness,
                usage,
            )
            .await
            .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
        }
        tx.commit().await?;
        if ran {
            self.observe_spend(leader, &outcome, &harness).await;
            self.log_call(leader, &outcome, &harness, session_row.as_ref())
                .await;
        }
        if fallback.is_none() {
            self.answer_obligations(&rows).await;
        }
        self.pass_claims(&outcome, &posted).await;
        // The next waiting message is handed over now, not at the next tick.
        self.wake.notify_one();
        self.after_commit(&leader.session, posted).await
    }

    /// Hands the report claims (`[[measure ...]]` sentences) of a finished turn's reply to the
    /// messenger side for each chat it was queued for: the marker never reaches the chat, and the
    /// claim is re-measured there and corrected in the thread when it no longer holds, as on
    /// origin/main.
    async fn pass_claims(&self, outcome: &TurnOutcome, posted: &[(i64, SessionKey)]) {
        let TurnOutcome::Finished { text, .. } = outcome else {
            return;
        };
        for (_, key) in posted {
            crate::ports::ports()
                .measure_reply_claims(&self.pool, key, text)
                .await;
        }
    }

    /// Teaches the spend guard what the turn of `leader` showed, as origin/main's core did: a
    /// failure naming an exhausted quota or an overage fences that agent (and the goal's lane),
    /// a finished turn lifts its lane's quota block. Nothing is retried here.
    async fn observe_spend(&self, leader: &Row, outcome: &TurnOutcome, harness: &str) {
        match outcome {
            TurnOutcome::Failed { message, .. } if !harness.is_empty() => {
                let observed = crate::spend_guard::observe_failure(
                    &self.pool,
                    harness,
                    leader.batch_key.as_deref(),
                    message,
                );
                if let Err(error) = observed.await {
                    tracing::warn!(%error, request = %leader.request_id, "a failed turn was not read for a spend signal");
                }
            }
            TurnOutcome::Finished { .. } => {
                let Some(goal) = leader.batch_key.as_deref() else {
                    return;
                };
                if let Err(error) =
                    crate::spend_guard::observe_success(&self.pool, goal, false).await
                {
                    tracing::warn!(%error, request = %leader.request_id, "the quota block of a lane was not lifted");
                }
            }
            _ => {}
        }
    }

    /// Posts the messenger replies just queued, then the app replies of `session`.
    async fn after_commit(
        &self,
        session: &str,
        posted: Vec<(i64, SessionKey)>,
    ) -> Result<(), MessageError> {
        for (outbox_id, key) in posted {
            // A post that fails stays in the outbox, whose retry sends it once.
            crate::chat::reply::post_queued(&self.pool, outbox_id, &key).await;
            self.track_commitments(outbox_id, &key).await;
        }
        self.deliver_pending(session).await?;
        self.settle_fallbacks().await;
        self.settled
            .send_modify(|count| *count = count.wrapping_add(1));
        self.wake.notify_one();
        Ok(())
    }

    /// Records a promise the reply in outbox row `outbox_id` makes ("I will report when it is
    /// done") in the commitment ledger, keyed by the conversation `key`, so its overdue
    /// follow-up is posted there; a reply that delivers an open promise closes it. A ledger that
    /// cannot be written is logged: the reply itself is already queued.
    async fn track_commitments(&self, outbox_id: i64, key: &SessionKey) {
        let text: Option<String> =
            match sqlx::query_scalar("SELECT text FROM chat_outbox WHERE id = ?")
                .bind(outbox_id)
                .fetch_optional(&self.pool)
                .await
            {
                Ok(text) => text,
                Err(error) => {
                    tracing::warn!(%error, outbox_id, "a reply was not read for its commitments");
                    return;
                }
            };
        let Some(text) = text else {
            return;
        };
        let judge = crate::judge::Judge::from_config(crate::judge::typesafe_from_env());
        let thread_ref = key.storage_key();
        if let Err(error) = crate::commitments::track(
            &self.pool,
            &judge,
            &key.channel_id,
            &thread_ref,
            &format!("outbox:{outbox_id}"),
            &text,
            chrono::Utc::now(),
        )
        .await
        {
            tracing::warn!(%error, outbox_id, "the commitments of a reply were not recorded");
        }
    }

    /// Hands the settled app replies of `session` to the subscribers and marks them posted.
    async fn deliver_pending(&self, session: &str) -> Result<(), MessageError> {
        let pending: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM supervisor_messages
              WHERE session = ? AND post_state = 'pending'
                AND state IN ('finished', 'failed', 'uncertain', 'cancelled')
              ORDER BY seq"
        ))
        .bind(session)
        .fetch_all(&self.pool)
        .await?;
        for row in pending {
            let message = self.view(&row).await?;
            // Marked first: a surface told twice (a crash right after the send) would show the
            // reply twice, one never told still reads it by its request id.
            let marked = sqlx::query(
                "UPDATE supervisor_messages SET post_state = 'posted'
                  WHERE request_id = ? AND post_state = 'pending'",
            )
            .bind(&row.request_id)
            .execute(&self.pool)
            .await?;
            if marked.rows_affected() == 0 {
                continue;
            }
            let turn_ms: Option<i64> = sqlx::query_scalar(
                "SELECT CAST((julianday(settled_at) - julianday(typed_at)) * 86400000 AS INTEGER)
                   FROM supervisor_messages WHERE request_id = ?",
            )
            .bind(&row.request_id)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
            let delivery = Delivery {
                request_id: message.request_id,
                session: message.session,
                origin: message.origin,
                state: message.state,
                reply: message.reply.unwrap_or_default(),
                turn_ms: turn_ms.and_then(|ms| u64::try_from(ms).ok()),
            };
            // No subscriber now is no loss: a surface reads the stored reply by its request id.
            if self
                .results
                .send(MessageEvent::Delivered(delivery))
                .is_err()
            {
                tracing::debug!(request_id = %row.request_id, "no app surface listens; the reply stays readable by its request id");
            }
        }
        Ok(())
    }
}

fn end_of(outcome: &TurnOutcome) -> TurnEnd {
    match outcome {
        TurnOutcome::Finished { .. } => TurnEnd::Completed,
        TurnOutcome::Failed { .. } => TurnEnd::Failed,
        TurnOutcome::Stopped => TurnEnd::Stopped,
        TurnOutcome::PaneGone => TurnEnd::PaneExited,
        TurnOutcome::Running | TurnOutcome::Unknown { .. } => TurnEnd::Unknown,
    }
}

/// Cancels `row` when it still waits, queueing its reply in the same transaction; a message that
/// no longer waits is refused and nothing is written.
async fn cancel_in(
    conn: &mut SqliteConnection,
    row: &Row,
) -> Result<Option<(i64, SessionKey)>, MessageError> {
    let cancelled = sqlx::query(&format!(
        "UPDATE supervisor_messages SET state = 'cancelled', settled_at = {NOW}
          WHERE request_id = ? AND state = 'accepted' AND joined IS NULL"
    ))
    .bind(&row.request_id)
    .execute(&mut *conn)
    .await?;
    if cancelled.rows_affected() == 0 {
        return Err(MessageError::new(
            MESSAGE_UNKNOWN,
            format!("message {} no longer waits", row.request_id),
        ));
    }
    let mut seen = HashSet::new();
    post(
        conn,
        row,
        MessageState::Cancelled,
        None,
        None,
        None,
        &mut seen,
    )
    .await
}

/// Queues the reply of `row` in the same transaction as its result: a messenger origin through
/// the chat outbox (returned, to post after the commit), an app origin as pending. A place already
/// in `seen` gets no second reply of the same turn. `asked` (a question to answer again) follows
/// a messenger reply.
async fn post(
    conn: &mut SqliteConnection,
    row: &Row,
    state: MessageState,
    outcome: Option<&TurnOutcome>,
    detail: Option<&str>,
    asked: Option<&str>,
    seen: &mut HashSet<String>,
) -> Result<Option<(i64, SessionKey)>, MessageError> {
    let origin = row.origin()?;
    if matches!(origin.reply, Reply::Silent) {
        return Ok(None);
    }
    if let Reply::Report { session, urgent } = &origin.reply {
        report_events(conn, row, state, outcome, session, *urgent, seen).await?;
        return Ok(None);
    }
    if !seen.insert(row.origin_address.clone()) {
        sqlx::query("UPDATE supervisor_messages SET post_state = 'merged' WHERE request_id = ?")
            .bind(&row.request_id)
            .execute(&mut *conn)
            .await?;
        return Ok(None);
    }
    let Reply::Messenger { session } = origin.reply else {
        sqlx::query("UPDATE supervisor_messages SET post_state = 'pending' WHERE request_id = ?")
            .bind(&row.request_id)
            .execute(&mut *conn)
            .await?;
        return Ok(None);
    };
    let mut text = reply_text(state, outcome, detail);
    if let Some(asked) = asked {
        text = format!("{text}\n\n{asked}");
    }
    parity::transcribe(&mut *conn, row, &session, &text).await?;
    let queued = crate::chat::reply::enqueue_reply(&mut *conn, &session, &text)
        .await
        .map_err(|error| MessageError::new(MESSAGE_STORE, error.to_string()))?;
    let Some(outbox_id) = queued else {
        // A reply that says nothing (`[SILENT]`) is not posted; its stored result stays.
        sqlx::query("UPDATE supervisor_messages SET post_state = 'none' WHERE request_id = ?")
            .bind(&row.request_id)
            .execute(&mut *conn)
            .await?;
        return Ok(None);
    };
    sqlx::query(
        "UPDATE supervisor_messages SET post_state = 'posted', outbox_id = ? WHERE request_id = ?",
    )
    .bind(outbox_id)
    .bind(&row.request_id)
    .execute(&mut *conn)
    .await?;
    Ok(Some((outbox_id, session)))
}

/// Reports the answer to the hub events of `row` to the conversation `key` through the owner
/// report gate, in the transaction that stores the result, so a restart neither loses nor
/// repeats it: a finished turn's reply once per place (nothing for `[SILENT]`), and for a turn
/// that failed, was stopped or whose outcome is unknown, every message's events as received.
/// The owner alert delivery loop posts what the gate sends.
async fn report_events(
    conn: &mut SqliteConnection,
    row: &Row,
    state: MessageState,
    outcome: Option<&TurnOutcome>,
    key: &SessionKey,
    urgent: bool,
    seen: &mut HashSet<String>,
) -> Result<(), MessageError> {
    use crate::supervisor::system_work::{report, report_unhandled, ENGINE_FAILED};
    let store = |error: crate::error::HubError| MessageError::new(MESSAGE_STORE, error.to_string());
    let queued = match (state, outcome) {
        (MessageState::Finished, Some(TurnOutcome::Finished { text, .. })) => {
            if !seen.insert(row.origin_address.clone()) {
                sqlx::query(
                    "UPDATE supervisor_messages SET post_state = 'merged' WHERE request_id = ?",
                )
                .bind(&row.request_id)
                .execute(&mut *conn)
                .await?;
                return Ok(());
            }
            let reply = crate::supervisor::project_record::strip_record_blocks(text);
            report(&mut *conn, key, &row.text, &reply, urgent)
                .await
                .map_err(store)?
        }
        _ => Some(
            report_unhandled(&mut *conn, key, &row.text, urgent, ENGINE_FAILED)
                .await
                .map_err(store)?,
        ),
    };
    let outbox_id = queued.and_then(|(_, outbox_id)| outbox_id);
    sqlx::query(
        "UPDATE supervisor_messages SET post_state = ?, outbox_id = ? WHERE request_id = ?",
    )
    .bind(if outbox_id.is_some() {
        "posted"
    } else {
        "none"
    })
    .bind(outbox_id)
    .bind(&row.request_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

mod later;
mod parity;
mod resume;
pub use parity::{waiting_of, Waiting};
pub use resume::claim_retry;
#[cfg(test)]
pub(crate) mod tests;

/// The daemon session a pane names, with or without its host.
fn backend_id(pane: &str) -> String {
    SessionRef::parse(pane)
        .map(|session| session.backend_session_id().to_owned())
        .unwrap_or_else(|_| pane.to_owned())
}

/// The title a person's session shows: their messenger and user id (`Slack U123`), never the
/// stored principal.
fn person_title(principal: &str) -> String {
    match principal.split_once(':') {
        Some((platform, rest)) => {
            let user = rest.rsplit(':').next().unwrap_or(rest);
            format!("{} {user}", capitalized(platform))
        }
        None => principal.to_owned(),
    }
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The channel's or person's name as its messenger shows it, when the message carries one.
fn readable(submission: &Submission) -> Option<&str> {
    submission
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

/// The title a channel session shows: its messenger and channel (`Slack #C123`, with the thread
/// when there is one), never the stored, length-prefixed address.
fn channel_title(address: &str) -> String {
    let Ok(key) = SessionKey::from_storage_key(address) else {
        return address.to_owned();
    };
    let platform = capitalized(&key.platform);
    match key.thread_id.as_deref().filter(|thread| !thread.is_empty()) {
        Some(thread) => format!("{platform} #{} ({thread})", key.channel_id),
        None => format!("{platform} #{}", key.channel_id),
    }
}

/// The owner's current local date and time with zone, at the head of every turn's text.
fn owner_clock_line(now: chrono::DateTime<chrono::Utc>) -> String {
    let locale = crate::locale::current();
    format!(
        "[Owner local time: {} ({}). Resolve today, tomorrow and other relative dates against this.]",
        locale.format(now, "%A %Y-%m-%d %H:%M"),
        locale.timezone
    )
}

/// The binding of the messenger chat (and thread) `key` of `provider` to the owner's supervisor,
/// made on first use, so the goals a turn there submits report back to that chat and thread once
/// (origin/main rule R-2, Decision O). `None` for an app origin, without an owner, or when the
/// binding cannot be read or made (its goals then report in the app).
async fn bind_origin(
    pool: &SqlitePool,
    provider: ChannelProvider,
    key: &SessionKey,
) -> Option<String> {
    if !provider.is_messenger() {
        return None;
    }
    let owner_principal = crate::chat::owner_turn::owner_principal(pool).await?;
    let address = crate::supervisor::ChannelAddress {
        provider,
        workspace_id: key.guild_id.clone().unwrap_or_default(),
        account_id: String::new(),
        channel_id: key.channel_id.clone(),
        thread_id: key.thread_id.clone().unwrap_or_default(),
        owner_principal,
    };
    // An existing binding keeps the project and goal scope the owner gave it, whichever account
    // made it: Slack's own routing binds a thread with its bot user and team, which a message's
    // key does not carry. The workspace narrows the search only where the key names one.
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT binding_id FROM supervisor_channel_bindings
          WHERE provider = ? AND channel_id = ? AND thread_id = ? AND owner_principal = ?
            AND (? = '' OR workspace_id = ?)
          ORDER BY created_at, rowid LIMIT 1",
    )
    .bind(address.provider.as_str())
    .bind(&address.channel_id)
    .bind(&address.thread_id)
    .bind(&address.owner_principal)
    .bind(&address.workspace_id)
    .bind(&address.workspace_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| tracing::warn!(%error, "a chat's binding was not read"))
    .ok()?;
    if existing.is_some() {
        return existing;
    }
    let identity = match crate::supervisor::identity_of(pool, &address.owner_principal).await {
        Ok(Some(identity)) => identity,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, "the owner's supervisor was not read; the chat is not bound");
            return None;
        }
    };
    match crate::supervisor::bind_channel(pool, &identity.supervisor_id, &address, None, None).await
    {
        Ok(binding) => Some(binding.binding_id),
        Err(error) => {
            tracing::warn!(%error, "a chat was not bound; its goals report in the app");
            None
        }
    }
}

/// Opens the turn of a message, as a member's turn when `member_only`.
async fn open_turn(
    tools: &PaneTools,
    member_only: bool,
    turn: OpenTurn<'_>,
) -> Result<u64, crate::supervisor::work_call::WorkToolRejection> {
    if member_only {
        tools.open_member_turn(turn).await
    } else {
        tools.open_turn(turn).await
    }
}
