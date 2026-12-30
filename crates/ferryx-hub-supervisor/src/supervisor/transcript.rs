//! The app transcript: the owner's conversation with the supervisor from the panel composer
//! (todo 7, G8, D11), persisted in `supervisor_app_transcript` (migration 0048).
//!
//! [`converse`] stores the owner's text, runs one turn in the retained conversation of channel
//! `"app"` and stores the reply. Both rows are keyed by request id, so a retried request never
//! duplicates a row and never repeats a finished turn.
//!
//! One request id is one flight ([`Flights`]): a duplicate that arrives while the first is still
//! running waits for it and returns its answer (`replayed: true`) instead of running a second
//! turn. A request dropped before it answered (the HTTP client went away) leaves a
//! `failed:<request id>` supervisor row, so the transcript never just loses it; sending the same
//! request id again runs the turn.
//!
//! A plain-language rule change ("retry every 5 min", optionally "... in mahoquot projects") is
//! not a conversation turn: it becomes a standing `upstreamRetry` rule in the [`RuleStore`] and
//! the reply carries the stored rule as evidence (`kind: "rule"`). Without a rule store the
//! request fails; nothing is claimed that did not happen. Any other reply's `evidence` stays
//! empty and the panel shows it as Unverified.
//!
//! A fresh owner turn also teaches owner memory: with a [`Converse::learning`] context the
//! owner's own words are queued for owner ingest in the background, the same way an admitted
//! request is (`memory::learn_in_background`). Learning never blocks the reply, and an
//! @-addressed instruction, a rule change or a replayed request teaches nothing.
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{SqliteConnection, SqliteExecutor, SqlitePool};
use tokio::sync::watch;

use super::message_answers;
use super::messages::{
    MessageError, MessageState, Messages, Origin, Place, Reply, SenderIn, Submission,
};
use super::obligations::{self, TurnEnd};
use super::panel_contract::{
    EvidenceRef, RuleKind, RuleScope, RuleStore, SessionRef, StandingRule,
};
use super::questions::{self, TurnEnded};
use super::request::{RequestContext, RequestFailure};
use super::{spoken, ChannelProvider};
use crate::chat::owner_turn;
use crate::chat::turns;
use crate::storage::WriteTx as _;
use crate::supervisor::fault::SupervisorFault;
use crate::supervisor::scope::ConversationScope;

/// The conversation channel of the app transcript.
pub const APP_CHANNEL: &str = "app";
/// Prefix of the request id a supervisor reply is stored under.
const REPLY_PREFIX: &str = "reply:";
/// Prefix of the request id the failure marker of a dropped request is stored under.
const FAILED_PREFIX: &str = "failed:";
/// Prefix of the request id a worker report is stored under (`report:<wake event id>`). Owner
/// request ids may not start with it, so a client can never occupy a report's row.
pub const REPORT_PREFIX: &str = "report:";
/// Prefix of the request id a holding or progress line ([`obligations`]) is stored under.
pub(super) const HOLDING_PREFIX: &str = "holding:";
/// Prefix of the request id a question that is open again ([`store_reopened`]) is stored under.
const REOPENED_PREFIX: &str = "reopened:";
/// Text of the failure marker.
const ABANDONED_TEXT: &str = "This request did not finish: the connection was dropped before the supervisor answered. Send it again to retry.";
/// Shortest retry interval a rule change may set, in seconds.
const MIN_RULE_SECS: u64 = 10;
/// Longest retry interval a rule change may set, in seconds.
const MAX_RULE_SECS: u64 = 86_400;
/// Longest owner message.
const MAX_TEXT_CHARS: usize = 64_000;
/// Longest request id.
const MAX_REQUEST_ID_CHARS: usize = 128;
/// The reply [`converse`] stores nothing for.
const SILENT: &str = "[SILENT]";
/// Messages one transcript page holds at most.
pub const PAGE_LIMIT: i64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    Owner,
    Supervisor,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Supervisor => "supervisor",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "owner" => Some(Self::Owner),
            "supervisor" => Some(Self::Supervisor),
            _ => None,
        }
    }
}

/// One stored message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptMessage {
    pub id: i64,
    pub role: Role,
    pub text: String,
    pub evidence: Vec<EvidenceRef>,
    pub request_id: String,
    pub created_at_ms: i64,
}

/// The body of one converse request, as the gateway and the desktop send it.
pub use ferryx_hub_proto::supervisor::ConverseInput;

/// One turn of the supervisor's conversation for the app channel.
#[async_trait]
pub trait AppConversation: Send + Sync {
    async fn converse(
        &self,
        scope: &ConversationScope,
        message: &str,
    ) -> Result<String, SupervisorFault>;
}

/// The request id prefix of a message the owner spoke: it is steered into a running turn and
/// its reply is read out by the voice surface.
pub const SPOKEN_PREFIX: &str = "voice:";

/// One app request on the message route: the owner's message goes to the default session (or
/// joins its running turn when spoken) and the turn's result is the reply.
pub struct RouteAppTurn {
    pub messages: std::sync::Arc<Messages>,
    pub pool: SqlitePool,
    pub input: ConverseInput,
    /// The surface the authenticated caller established.
    pub adapter: ChannelProvider,
}

#[async_trait]
impl AppConversation for RouteAppTurn {
    async fn converse(
        &self,
        _scope: &ConversationScope,
        message: &str,
    ) -> Result<String, SupervisorFault> {
        // H-1: a hub that is stopping (a restart) closed its store under the waiting request: that
        // is "restarting, try again", typed, never a store error worded as a provider failure.
        let failed = |error: MessageError| {
            if self.pool.is_closed() {
                restarting()
            } else {
                SupervisorFault::provider(&error.to_string())
            }
        };
        if self.pool.is_closed() {
            return Err(restarting());
        }
        let input = &self.input;
        let request_id = input.request_id.as_str();
        let Some(owner) = owner_turn::owner_principal(&self.pool).await else {
            if self.pool.is_closed() {
                return Err(restarting());
            }
            return Err(SupervisorFault::provider(
                "this installation has no single supervisor owner",
            ));
        };
        let spoken = request_id.starts_with(SPOKEN_PREFIX);
        // A retry submits what was stored: the answered question and the records the text was
        // completed with are not the same a second time.
        let text = match self.messages.message(request_id).await.map_err(failed)? {
            Some(stored) => stored.text,
            None => self
                .answered(&owner, message)
                .await
                .unwrap_or_else(|| message.to_owned()),
        };
        let submission = Submission {
            request_id: request_id.to_owned(),
            sender: SenderIn::Person(owner.clone()),
            origin: Origin {
                surface: self.adapter,
                place: Place::Private,
                reply: Reply::App {
                    client: if spoken { "voice" } else { APP_CHANNEL }.to_owned(),
                },
            },
            text,
            session: None,
            cwd: None,
            title: None,
        };
        let origin = submission.origin.clone();
        let results = self.messages.subscribe();
        let accepted = if spoken {
            self.messages.steer(submission).await
        } else {
            self.messages.submit(submission).await
        }
        .map_err(failed)?;
        let reply = spoken::reply(&self.messages, results, &accepted, &origin);
        tokio::pin!(reply);
        // The watched flag is not held across the awaits below.
        let owner_stop = |mut stop: tokio::sync::watch::Receiver<bool>| async move {
            stop.wait_for(|stopped| *stopped).await.map(|_| ())
        };
        // [`converse`] registered it.
        let settled = match turns::cancelled(&turn_key(request_id)) {
            Some(stop) => tokio::select! {
                settled = &mut reply => settled,
                Ok(()) = owner_stop(stop) => {
                    self.messages
                        .stop(&accepted.session, &SenderIn::Person(owner))
                        .await
                        .map_err(failed)?;
                    reply.await
                }
            },
            None => reply.await,
        }
        .map_err(failed)?;
        let Some(settled) = settled else {
            // Answered with the earlier message whose turn it joined.
            return Ok(SILENT.to_owned());
        };
        let said = settled.reply.unwrap_or_default();
        match settled.state {
            MessageState::Failed => Err(SupervisorFault::provider(&said)),
            _ if said.trim().is_empty() => Ok(SILENT.to_owned()),
            _ => Ok(said),
        }
    }
}

/// The fault an app request gets while the hub restarts: the app shows it in plain words, and
/// the same request id sent again is answered by the restarted hub from what was stored.
fn restarting() -> SupervisorFault {
    SupervisorFault::not_running("the supervisor is restarting; send it again in a moment")
}

impl RouteAppTurn {
    /// The message as the answer to a question the retired core asked, when it is one. The
    /// question the app sent it for is recorded for its pane turn
    /// ([`message_answers::note_reference`]).
    async fn answered(&self, owner: &str, message: &str) -> Option<String> {
        let channel = super::app_work::APP_TURNS;
        let place = message_answers::Place {
            owner,
            adapter: channel.adapter,
            conversation_id: APP_CHANNEL,
            channel_id: APP_CHANNEL,
            thread_id: None,
        };
        let actor = channel.actor(owner, &self.input.request_id, self.input.text.trim());
        let reference = self.input.question_id.clone();
        let reference = reference.map(questions::Reference::Question);
        if let Some(reference) = &reference {
            let noted =
                message_answers::note_reference(&self.pool, &self.input.request_id, reference);
            if let Err(error) = noted.await {
                tracing::warn!(%error, "the question of an app message was not recorded");
            }
        }
        let unnamed = addressed_sessions(message).is_empty();
        message_answers::take_answer(&self.pool, &place, &actor, reference.as_ref(), unnamed).await
    }
}

/// The conversation scope of every app turn: no project, channel `"app"`.
pub fn app_scope() -> ConversationScope {
    ConversationScope {
        project_id: None,
        channel_key: APP_CHANNEL.to_owned(),
    }
}

/// Wall clock in milliseconds; callers inject their own in tests.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn internal(message: impl std::fmt::Display) -> RequestFailure {
    RequestFailure::new("INTERNAL", message.to_string())
}

type Row = (i64, String, String, String, String, i64);

const COLUMNS: &str = "id, role, text, evidence_json, request_id, created_at";

fn decode(row: Row) -> Result<TranscriptMessage, RequestFailure> {
    let (id, role, text, evidence, request_id, created_at_ms) = row;
    Ok(TranscriptMessage {
        id,
        role: Role::parse(&role)
            .ok_or_else(|| internal(format!("transcript row {id} has role {role}")))?,
        text,
        evidence: serde_json::from_str(&evidence)
            .map_err(|error| internal(format!("transcript row {id} evidence: {error}")))?,
        request_id,
        created_at_ms,
    })
}

/// The message stored under `request_id`, if any.
pub async fn by_request(
    pool: &SqlitePool,
    request_id: &str,
) -> Result<Option<TranscriptMessage>, RequestFailure> {
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM supervisor_app_transcript WHERE request_id = ?"
    ))
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    row.map(decode).transpose()
}

/// Appends a message unless `request_id` is already stored. Returns the stored message (the
/// earlier one on a repeat, unchanged) and whether this call inserted it. A stored reply is what
/// the owner reads, so the questions its turn asked are his to answer from the same transaction on:
/// a crash before the request settles does not take back one the transcript shows.
pub async fn append(
    pool: &SqlitePool,
    role: Role,
    text: &str,
    evidence: &[EvidenceRef],
    request_id: &str,
    now_ms: i64,
) -> Result<(TranscriptMessage, bool), RequestFailure> {
    let mut tx = pool.begin_write().await?;
    let inserted = insert(&mut tx, role, text, evidence, request_id, now_ms).await?;
    tx.commit().await?;
    let stored = by_request(pool, request_id)
        .await?
        .ok_or_else(|| internal(format!("transcript row {request_id} vanished after insert")))?;
    Ok((stored, inserted))
}

/// The writes of [`append`], for a caller that stores more in the same transaction. Returns
/// whether it inserted.
pub(crate) async fn insert(
    conn: &mut SqliteConnection,
    role: Role,
    text: &str,
    evidence: &[EvidenceRef],
    request_id: &str,
    now_ms: i64,
) -> Result<bool, RequestFailure> {
    let evidence_json = serde_json::to_string(evidence).map_err(internal)?;
    let done = sqlx::query(
        "INSERT INTO supervisor_app_transcript (role, text, evidence_json, request_id, created_at)
         VALUES (?, ?, ?, ?, ?) ON CONFLICT(request_id) DO NOTHING",
    )
    .bind(role.as_str())
    .bind(text)
    .bind(evidence_json)
    .bind(request_id)
    .bind(now_ms)
    .execute(&mut *conn)
    .await?;
    let adapter = ChannelProvider::DESKTOP.as_str();
    if let Some(answered) = request_id.strip_prefix(REPLY_PREFIX) {
        questions::settle_turn(conn, adapter, answered, TurnEnded::Completed).await?;
    }
    Ok(done.rows_affected() == 1)
}

/// The last thing the supervisor had said in the app by `at_ms`. Neither the marker of a dropped
/// request ([`ABANDONED_TEXT`]) nor a line that he is still at work ([`HOLDING_PREFIX`]) counts.
pub async fn newest_said(db: impl SqliteExecutor<'_>, at_ms: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT text FROM supervisor_app_transcript
          WHERE role = 'supervisor' AND created_at <= ?1
            AND substr(request_id, 1, length(?2)) <> ?2
            AND substr(request_id, 1, length(?3)) <> ?3
          ORDER BY id DESC LIMIT 1",
    )
    .bind(at_ms)
    .bind(FAILED_PREFIX)
    .bind(HOLDING_PREFIX)
    .fetch_optional(db)
    .await
}

/// Stores `text`, which shows a question that is open again
/// ([`obligations::show_reopened`]), and returns the request id it is stored under.
pub(super) async fn store_reopened(
    conn: &mut SqliteConnection,
    text: &str,
) -> sqlx::Result<String> {
    let request_id = format!("{REOPENED_PREFIX}{}", uuid::Uuid::new_v4());
    sqlx::query(
        "INSERT INTO supervisor_app_transcript (role, text, evidence_json, request_id, created_at)
         VALUES (?, ?, '[]', ?, ?)",
    )
    .bind(Role::Supervisor.as_str())
    .bind(text)
    .bind(&request_id)
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(request_id)
}

/// Up to `limit` messages after `cursor` (a message id; 0 starts from the beginning, a negative
/// cursor gives the newest `limit`), oldest first. `nextCursor` is the last id returned, or `cursor` when the page is empty; pass it
/// back to continue. `hasMore` says whether another page follows.
pub async fn page(pool: &SqlitePool, cursor: i64, limit: i64) -> Result<Value, RequestFailure> {
    let limit = limit.clamp(1, PAGE_LIMIT);
    let cursor = if cursor < 0 {
        sqlx::query_scalar(
            "SELECT COALESCE(MIN(id), 1) - 1 FROM
                (SELECT id FROM supervisor_app_transcript ORDER BY id DESC LIMIT ?)",
        )
        .bind(limit)
        .fetch_one(pool)
        .await?
    } else {
        cursor
    };
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM supervisor_app_transcript WHERE id > ? ORDER BY id LIMIT ?"
    ))
    .bind(cursor)
    .bind(limit + 1)
    .fetch_all(pool)
    .await?;
    let has_more = i64::try_from(rows.len()).map_or(true, |count| count > limit);
    let messages = rows
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(decode)
        .collect::<Result<Vec<_>, _>>()?;
    let next = messages.last().map_or(cursor, |message| message.id);
    Ok(json!({"messages": messages, "nextCursor": next, "hasMore": has_more}))
}

fn reply_request_id(request_id: &str) -> String {
    format!("{REPLY_PREFIX}{request_id}")
}

fn failed_request_id(request_id: &str) -> String {
    format!("{FAILED_PREFIX}{request_id}")
}

/// Stores a worker report as one supervisor row keyed by its wake event id. A replay of the same
/// report returns the stored row and `false`; nothing is written twice.
pub async fn store_report(
    pool: &SqlitePool,
    wake_event_id: &str,
    body: &str,
    now_ms: i64,
) -> Result<(TranscriptMessage, bool), RequestFailure> {
    append(
        pool,
        Role::Supervisor,
        body,
        &[],
        &format!("{REPORT_PREFIX}{wake_event_id}"),
        now_ms,
    )
    .await
}

fn invalid(message: impl Into<String>) -> RequestFailure {
    RequestFailure::new("INVALID_REQUEST", message)
}

type Outcome = Result<Value, RequestFailure>;

fn abandoned() -> RequestFailure {
    RequestFailure::new(
        "SUPERVISOR_UNAVAILABLE",
        "the request was dropped before the supervisor answered; send it again with the same requestId",
    )
}

/// The code of a request whose wait for the reply ended because the daemon hands over: the
/// owner's message is stored and its turn goes on in its pane. The caller asks again with the
/// same request id and gets the reply once it is stored, never a second turn.
pub const REPLY_HANDED_OVER: &str = "SUPERVISOR_REPLY_HANDED_OVER";

pub fn handed_over() -> RequestFailure {
    RequestFailure::new(
        REPLY_HANDED_OVER,
        "the daemon is handing over; the message is stored and its turn goes on: ask again with the same requestId for the reply",
    )
}

/// The requests running right now, one flight per request id. Owned by the daemon's gateway
/// state, never global, so two hubs never share a flight.
#[derive(Default)]
pub struct Flights {
    active: Mutex<HashMap<String, watch::Sender<Option<Outcome>>>>,
    /// True while the daemon hands over: no request waits for its reply then
    /// ([`Flights::release_for_handover`]).
    released: watch::Sender<bool>,
    #[cfg(any(test, feature = "test-support"))]
    markers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

enum Entry<'a> {
    Lead(Lead<'a>),
    Follow(watch::Receiver<Option<Outcome>>),
}

impl Flights {
    /// The caller leads the flight of `request_id`, or follows the one already running.
    fn enter<'a>(
        &'a self,
        request_id: &str,
        pool: &SqlitePool,
        now: &'a (dyn Fn() -> i64 + Send + Sync),
    ) -> Entry<'a> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = active.get(request_id) {
            return Entry::Follow(flight.subscribe());
        }
        let (sender, _) = watch::channel(None);
        active.insert(request_id.to_owned(), sender);
        Entry::Lead(Lead {
            flights: self,
            request_id: request_id.to_owned(),
            pool: pool.clone(),
            now,
            armed: true,
        })
    }

    /// Ends the flight of `request_id` and hands `outcome` to everyone waiting on it.
    fn release(&self, request_id: &str, outcome: Outcome) {
        let flight = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id);
        if let Some(flight) = flight {
            flight.send_replace(Some(outcome));
        }
    }

    /// The daemon closed its handover gate (`true`) or reopened it after an aborted handover
    /// (`false`). While released, every request waiting for its reply, and every one that would
    /// start waiting, answers [`REPLY_HANDED_OVER`] at once: a reply wait is not in-flight work
    /// the handover drain has to wait for. Requests that change state still finish first.
    pub fn release_for_handover(&self, released: bool) {
        self.released.send_replace(released);
    }

    /// Resolves while the flights are released for a handover. Level-triggered, so a request
    /// that starts waiting after the release ends at once too.
    pub async fn handing_over(&self) {
        let mut released = self.released.subscribe();
        if released.wait_for(|released| *released).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Waits for every failure marker a dropped request scheduled.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn settle(&self) {
        let tasks: Vec<_> =
            std::mem::take(&mut *self.markers.lock().unwrap_or_else(PoisonError::into_inner));
        for task in tasks {
            let _ = task.await;
        }
    }
}

/// The leader of a flight. Dropping it before [`Lead::finish`] means the request future was
/// dropped mid-turn: the flight ends as abandoned and a failure marker row is written.
struct Lead<'a> {
    flights: &'a Flights,
    request_id: String,
    pool: SqlitePool,
    now: &'a (dyn Fn() -> i64 + Send + Sync),
    armed: bool,
}

impl Lead<'_> {
    fn finish(mut self, outcome: &Outcome) {
        self.armed = false;
        self.flights.release(&self.request_id, outcome.clone());
    }
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.flights.release(&self.request_id, Err(abandoned()));
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        let request_id = self.request_id.clone();
        let at = (self.now)();
        let task = runtime.spawn(crate::running_bot::carry(async move {
            // One statement, so a retry that answers meanwhile never gets a marker after its
            // reply: only a request that stored its owner text and has no reply is marked. A
            // request whose message the route still holds or runs is not marked either: only the
            // wait was dropped (a standby's handover gate ended the forwarded converse and its
            // connection to the holder), the turn goes on, and the same request id collects
            // its reply.
            let _ = sqlx::query(
                "INSERT INTO supervisor_app_transcript (role, text, evidence_json, request_id, created_at)
                 SELECT 'supervisor', ?, '[]', ?, ?
                 WHERE EXISTS (SELECT 1 FROM supervisor_app_transcript WHERE request_id = ?)
                   AND NOT EXISTS (SELECT 1 FROM supervisor_app_transcript WHERE request_id = ?)
                   AND NOT EXISTS (SELECT 1 FROM supervisor_messages WHERE request_id = ?
                                     AND state IN ('accepted', 'handed', 'typed'))
                 ON CONFLICT(request_id) DO NOTHING",
            )
            .bind(ABANDONED_TEXT)
            .bind(failed_request_id(&request_id))
            .bind(at)
            .bind(&request_id)
            .bind(reply_request_id(&request_id))
            .bind(&request_id)
            .execute(&pool)
            .await;
        }));
        #[cfg(any(test, feature = "test-support"))]
        self.flights
            .markers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
        #[cfg(not(any(test, feature = "test-support")))]
        drop(task);
    }
}

async fn follow(mut flight: watch::Receiver<Option<Outcome>>) -> Outcome {
    let settled = flight
        .wait_for(|outcome| outcome.is_some())
        .await
        .map_err(|_| abandoned())?;
    let outcome = match settled.as_ref() {
        Some(Ok(answer)) => {
            let mut answer = answer.clone();
            answer["replayed"] = json!(true);
            Ok(answer)
        }
        Some(Err(failure)) => Err(failure.clone()),
        None => Err(abandoned()),
    };
    outcome
}

/// A parsed "retry every N unit [in X projects]" instruction.
#[derive(Debug, PartialEq, Eq)]
struct RuleChange {
    secs: u64,
    repo: Option<String>,
}

static RULE_CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\W*(?:(?:please|always|from\s+now\s+on)[\s,]+)*retry(?:\s+(?:upstream|proxy|failed|failing)\s+(?:errors?|requests?|calls?|turns?))?\s+every\s+(\d+)\s*(seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h)\b(?:\s+(?:in|for|on)\s+([\w./-]+)\s+(?:projects?|repos?|repositories))?\W*$",
    )
    .expect("rule change pattern")
});

/// `Ok(None)` when the text is not a rule change; an out-of-range interval is refused.
fn parse_rule_change(text: &str) -> Result<Option<RuleChange>, RequestFailure> {
    let Some(found) = RULE_CHANGE.captures(text) else {
        return Ok(None);
    };
    let factor = match found[2].to_ascii_lowercase().chars().next() {
        Some('h') => 3_600,
        Some('m') => 60,
        _ => 1,
    };
    let secs = found[1]
        .parse::<u64>()
        .ok()
        .and_then(|amount| amount.checked_mul(factor))
        .filter(|secs| (MIN_RULE_SECS..=MAX_RULE_SECS).contains(secs))
        .ok_or_else(|| invalid("a retry interval must be between 10 seconds and 24 hours"))?;
    Ok(Some(RuleChange {
        secs,
        repo: found.get(3).map(|repo| repo.as_str().to_owned()),
    }))
}

fn human_interval(secs: u64) -> String {
    if secs.is_multiple_of(3_600) {
        format!("{} h", secs / 3_600)
    } else if secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// Writes the standing rule and returns the reply text and the evidence, both built from the
/// rule the store returned, not from what was asked for.
async fn apply_rule_change(
    ctx: &Converse<'_>,
    owner: &TranscriptMessage,
    change: &RuleChange,
) -> Result<(String, Vec<EvidenceRef>), RequestFailure> {
    let Some(store) = ctx.rules else {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "standing rules are not installed in this daemon; no rule was changed",
        ));
    };
    let storage = |error: crate::error::HubError| RequestFailure::new("STORAGE", error.to_string());
    let scope = RuleScope {
        repo: change.repo.clone(),
        ..RuleScope::default()
    };
    // The same scope keeps one retry rule: replace it in place, so a repeat never stacks rules.
    let existing = store
        .list()
        .await
        .map_err(storage)?
        .into_iter()
        .find(|rule| rule.kind == RuleKind::UpstreamRetry && rule.scope == scope);
    let stored = store
        .upsert(StandingRule {
            id: existing.map_or(0, |rule| rule.id),
            scope: scope.clone(),
            kind: RuleKind::UpstreamRetry,
            params: json!({ "backoffSecs": [change.secs], "thenEverySecs": change.secs }),
            created_from_message_id: Some(owner.id.to_string()),
            created_at_ms: (ctx.now)(),
        })
        .await
        .map_err(storage)?;
    let secs = stored.params["thenEverySecs"].as_u64();
    if stored.kind != RuleKind::UpstreamRetry || stored.scope != scope || secs != Some(change.secs)
    {
        return Err(internal(format!(
            "rule store returned rule {} that does not match the requested change",
            stored.id
        )));
    }
    let target = stored.scope.repo.as_deref().map_or_else(
        || "every session".to_owned(),
        |repo| format!("{repo} projects"),
    );
    Ok((
        format!(
            "Standing rule #{}: retry upstream errors every {} ({} s) for {target}.",
            stored.id,
            human_interval(change.secs),
            change.secs
        ),
        vec![EvidenceRef {
            kind: "rule".into(),
            id: stored.id.to_string(),
        }],
    ))
}

/// What [`turn_message`] appends to a message whose owner addressed sessions with @.
const ADDRESSED_OPEN: &str = "\n\n[The owner addressed these sessions with @: ";
const ADDRESSED_CLOSE: &str = "]";

/// The message the supervisor receives: the owner's text, plus the sessions it names so the
/// supervisor never has to guess a write target.
pub fn turn_message(text: &str, mentions: &[SessionRef]) -> String {
    if mentions.is_empty() {
        return text.to_owned();
    }
    let refs: Vec<&str> = mentions.iter().map(SessionRef::as_str).collect();
    format!("{text}{ADDRESSED_OPEN}{}{ADDRESSED_CLOSE}", refs.join(", "))
}

/// The sessions a message from [`turn_message`] says the owner addressed: the exact inverse of
/// the trailer it adds, so the work tools read the mentions the transcript recorded instead of
/// parsing the owner's prose.
pub fn addressed_sessions(message: &str) -> Vec<SessionRef> {
    let Some(at) = message.rfind(ADDRESSED_OPEN) else {
        return Vec::new();
    };
    let Some(list) = message[at + ADDRESSED_OPEN.len()..].strip_suffix(ADDRESSED_CLOSE) else {
        return Vec::new();
    };
    list.split(", ")
        .filter_map(|raw| SessionRef::parse(raw).ok())
        .collect()
}

/// What one converse request runs against.
pub struct Converse<'a> {
    pub pool: &'a SqlitePool,
    pub engine: &'a dyn AppConversation,
    /// The surface this request came from, as the authenticated caller established it: the
    /// desktop app, the CLI, MCP, or a paired phone. It names the obligation's adapter, so a
    /// phone turn's obligation is not recorded (and re-armed) as the app's.
    pub adapter: ChannelProvider,
    /// The standing rules; `None` when this daemon has none, which refuses rule changes.
    pub rules: Option<&'a dyn RuleStore>,
    pub flights: &'a Flights,
    pub now: &'a (dyn Fn() -> i64 + Send + Sync),
    /// Called each time the transcript gained a row, so views can refetch while a turn runs.
    pub changed: &'a (dyn Fn() + Send + Sync),
    /// The owner the app chat speaks as and the surface it came from, so a fresh owner turn
    /// can teach owner memory. `None` leaves learning off.
    pub learning: Option<&'a RequestContext>,
}

/// One owner message and the supervisor's reply to it.
///
/// The owner's text is stored first, so it survives a failed turn; retrying the same request id
/// runs the turn again and stores the reply (`replayed: false`). A finished request answers from
/// the stored rows without a second turn, and a duplicate that arrives mid-turn waits for the
/// first and returns its answer, both with `replayed: true`.
pub async fn converse(ctx: &Converse<'_>, input: &ConverseInput) -> Outcome {
    let request_id = input.request_id.as_str();
    if request_id.is_empty()
        || request_id.chars().count() > MAX_REQUEST_ID_CHARS
        || request_id.chars().any(char::is_control)
        || request_id.starts_with(REPLY_PREFIX)
        || request_id.starts_with(FAILED_PREFIX)
        || request_id.starts_with(REPORT_PREFIX)
    {
        return Err(invalid(format!(
            "requestId must be 1-{MAX_REQUEST_ID_CHARS} printable characters and not start with {REPLY_PREFIX}, {FAILED_PREFIX} or {REPORT_PREFIX}"
        )));
    }
    let text = input.text.trim();
    if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
        return Err(invalid(format!(
            "text must be 1-{MAX_TEXT_CHARS} characters"
        )));
    }
    let mentions = input
        .mentions
        .iter()
        .map(|raw| SessionRef::parse(raw).map_err(|error| invalid(error.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    // A message addressed to sessions with @ is an instruction to them, never a rule change.
    let change = if mentions.is_empty() {
        parse_rule_change(text)?
    } else {
        None
    };

    let lead = match ctx.flights.enter(request_id, ctx.pool, ctx.now) {
        Entry::Follow(flight) => return follow(flight).await,
        Entry::Lead(lead) => lead,
    };
    let adapter = ctx.adapter.as_str();
    let request = obligations::open_and_arm(
        ctx.pool,
        &obligations::OwnerRequest {
            adapter,
            conversation_id: APP_CHANNEL,
            source_message_id: request_id,
            channel_id: None,
            thread_id: None,
            text,
            // A rule change needs the daemon's rule store, which only its caller brings.
            resume: change
                .is_none()
                .then(|| obligations::Resume::App {
                    adapter: adapter.to_owned(),
                    input: input.clone(),
                })
                .as_ref(),
        },
    )
    .await;
    request.started().await;
    let question_id = input.question_id.as_deref();
    let mut turn = None;
    let outcome = run(
        ctx,
        request_id,
        text,
        &mentions,
        question_id,
        change.as_ref(),
        &mut turn,
    )
    .await;
    let stopped = turn.as_ref().is_some_and(|turn| *turn.stop().borrow());
    if matches!(&outcome, Err(failure) if failure.code == REPLY_HANDED_OVER) {
        // Only the wait ended: the request stays open and unanswered, so the same request id
        // (asked again here or on the successor, or resumed by its obligation) collects the
        // reply of the turn that goes on. No failure is recorded and no marker is written.
        drop(turn);
        lead.finish(&outcome);
        return outcome;
    }
    // The reply is in the transcript the app reads, so it is delivered as it is stored.
    let end = match &outcome {
        Ok(done) if done["reply"].is_null() => TurnEnd::Silence,
        Ok(_) => TurnEnd::Answer(""),
        // As in a messenger: what the owner stopped does not run again by itself.
        Err(_) if stopped => TurnEnd::Stopped,
        Err(failure) => TurnEnd::Failed {
            error: &failure.code,
            notice: "",
        },
    };
    request.settle(None, end).await;
    // The answer just stored may hide a question that a stopped turn gave back meanwhile.
    Box::pin(obligations::show_reopened(ctx.pool)).await;
    // "Stop everything" waits for this before it answers.
    drop(turn);
    lead.finish(&outcome);
    outcome
}

/// The registration of the turn of the app message `request_id` ([`turns`]).
fn turn_key(request_id: &str) -> String {
    format!("app:{request_id}")
}

/// Runs an app request again: its earlier turn failed or was cut off. The answer lands in the
/// transcript, where every panel surface reads it, and is announced to the open ones.
pub async fn resume(
    pool: &SqlitePool,
    route: &std::sync::Arc<super::messages::Messages>,
    adapter: &str,
    input: &ConverseInput,
) {
    let Ok(adapter) = adapter.parse::<ChannelProvider>() else {
        return;
    };
    let route = std::sync::Arc::clone(route);
    let runtime = crate::supervisor::SupervisorRuntime::current();
    let engine = RouteAppTurn {
        messages: route,
        pool: pool.clone(),
        input: input.clone(),
        adapter,
    };
    let ctx = Converse {
        pool,
        engine: &engine,
        adapter,
        rules: None,
        flights: &Flights::default(),
        now: &now_ms,
        changed: &|| runtime.changes().announce_converse(&input.request_id),
        learning: None,
    };
    if let Err(failure) = converse(&ctx, input).await {
        tracing::warn!(code = %failure.code, "an app request was not answered again");
    }
}

/// `said` in place of the turn of the app message `request_id`, with the question a stop would
/// hide ([`super::owner_commands::with_question`]).
async fn keep_question(
    pool: &SqlitePool,
    request_id: &str,
    text: &str,
    question_id: Option<&str>,
    said: String,
) -> String {
    let Some(owner) = owner_turn::owner_principal(pool).await else {
        return said;
    };
    let channel = super::app_work::APP_TURNS;
    let actor = channel.actor(&owner, request_id, text);
    let conversation = questions::Conversation::channel(channel.adapter, APP_CHANNEL);
    let reference = question_id.map(|id| questions::Reference::Question(id.to_owned()));
    super::owner_commands::with_question(pool, &actor, &conversation, reference.as_ref(), said)
        .await
}

/// Answers or runs one request. The turn it runs is left registered in `turn` until the caller has
/// settled the request.
async fn run(
    ctx: &Converse<'_>,
    request_id: &str,
    text: &str,
    mentions: &[SessionRef],
    question_id: Option<&str>,
    change: Option<&RuleChange>,
    turn: &mut Option<turns::TurnGuard>,
) -> Outcome {
    let pool = ctx.pool;
    let (owner, fresh) = append(pool, Role::Owner, text, &[], request_id, (ctx.now)()).await?;
    if fresh {
        (ctx.changed)();
    }
    // Only a fresh owner turn teaches, and only what the owner wrote in their own words: an
    // @-addressed instruction is an order to sessions and a rule change is a rule, not a
    // preference. A replay learns nothing, so the same message never teaches twice.
    let learning = match ctx.learning {
        Some(context) if fresh && mentions.is_empty() && change.is_none() => Some(
            super::memory::learn_in_background(pool, context, request_id, None, &owner.text),
        ),
        _ => None,
    };
    let reply_id = reply_request_id(request_id);
    if !fresh {
        if let Some(reply) = by_request(pool, &reply_id).await? {
            return Ok(json!({"owner": owner, "reply": reply, "replayed": true}));
        }
        if was_silent(pool, request_id).await? {
            return Ok(
                json!({"owner": owner, "reply": Value::Null, "replayed": true, "silent": true}),
            );
        }
    }
    // The stored text drives the turn, so a retry with different text cannot fork the request.
    // The owner's direct commands need no engine: "resume" must work while the core is fenced.
    let held = super::owner_commands::hold_questions(&owner.text);
    let command = match change {
        None if mentions.is_empty() => super::owner_commands::handle(pool, &owner.text).await,
        _ => None,
    };
    // Until the reply is stored below; a message for a turn holds nothing.
    let _held = held.filter(|_| command.is_some());
    let command = match command {
        None if change.is_none() => {
            // Registered before the stop is read, so a stop either is read here or ends this turn.
            *turn = Some(turns::begin(&turn_key(request_id), APP_CHANNEL));
            let mut notice = super::owner_commands::stopped_notice(pool).await;
            if notice.is_some() {
                // The owner is told to send it again, so no earlier run of it is finished: the
                // question it answered is his again, and the notice shows it. Work an earlier run
                // already registered is named instead: sent again, it would start twice.
                let mut tx = pool.begin_write().await?;
                let app = ChannelProvider::DESKTOP.as_str();
                questions::settle_turn(&mut tx, app, request_id, TurnEnded::Cut).await?;
                let language = obligations::OwnerLanguage::detect(&owner.text).code();
                let started = obligations::started_line(&mut tx, app, request_id, language).await?;
                tx.commit().await?;
                notice = started.or(notice);
            }
            notice
        }
        command => command,
    };
    let command = match command {
        Some(said) => Some(keep_question(pool, request_id, &owner.text, question_id, said).await),
        None => None,
    };
    let (answer, evidence) = match (change, command) {
        (_, Some(reply)) => (reply, Vec::new()),
        (Some(change), None) => apply_rule_change(ctx, &owner, change).await?,
        // An engine reply is unattested: no evidence, shown as Unverified.
        (None, None) => {
            // The owner typed this in the app: it closes the record items it names.
            let message = super::project_record::owner_turn_message(
                pool,
                &owner.text,
                &turn_message(&owner.text, mentions),
                chrono::DateTime::from_timestamp_millis((ctx.now)())
                    .unwrap_or_else(chrono::Utc::now),
            )
            .await;
            // The submission is stored before the engine waits on the turn, so ending the wait
            // here never types the message twice: asked again, the stored message is joined.
            let scope = app_scope();
            let answer = tokio::select! {
                answer = ctx.engine.converse(&scope, &message) => answer
                    .map_err(|fault| RequestFailure::new(fault.code(), fault.to_string()))?,
                () = ctx.flights.handing_over() => return Err(handed_over()),
            };
            (answer, Vec::new())
        }
    };
    if evidence.is_empty() && crate::chat::reply::is_explicit_silence(&answer) {
        // The supervisor chose silence: no reply row, nothing shown. The owner was answered by
        // it, and a retry of the same request answers from the marker instead of a new turn.
        mark_silent(pool, request_id).await?;
        (ctx.changed)();
        let mut done =
            json!({"owner": owner, "reply": Value::Null, "replayed": false, "silent": true});
        if let (Some(learning), Some(fields)) = (learning, done.as_object_mut()) {
            fields.insert("learning".into(), learning);
        }
        return Ok(done);
    }
    let (reply, _) = append(
        pool,
        Role::Supervisor,
        &answer,
        &evidence,
        &reply_id,
        (ctx.now)(),
    )
    .await?;
    (ctx.changed)();
    let mut done = json!({"owner": owner, "reply": reply, "replayed": false});
    if let (Some(learning), Some(fields)) = (learning, done.as_object_mut()) {
        fields.insert("learning".into(), learning);
    }
    Ok(done)
}

/// The hub-meta key that records a request the supervisor answered with silence.
fn silent_key(request_id: &str) -> String {
    format!("supervisor_app_silent:{request_id}")
}

/// Records that `request_id` was answered with silence, so its retry returns no reply.
async fn mark_silent(pool: &SqlitePool, request_id: &str) -> Result<(), RequestFailure> {
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES(?, '1') ON CONFLICT(key) DO NOTHING")
        .bind(silent_key(request_id))
        .execute(pool)
        .await?;
    Ok(())
}

async fn was_silent(pool: &SqlitePool, request_id: &str) -> Result<bool, RequestFailure> {
    let marked: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(silent_key(request_id))
        .fetch_optional(pool)
        .await?;
    Ok(marked.is_some())
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use crate::supervisor::messages::{Messages, SessionDefaults};
    use crate::supervisor::pane_session::{tests::rig, SessionChoice, DEFAULT_AGENT};

    /// H-1: an app request reaching a hub whose store closed for a restart gets the typed
    /// "restarting" fault (MHC_NOT_RUNNING), not the store's raw error as MHC_PROVIDER.
    #[tokio::test]
    async fn an_app_request_during_a_hub_restart_is_told_it_restarts() {
        let rig = rig(true).await;
        let messages = std::sync::Arc::new(Messages::new(
            rig.pool.clone(),
            std::sync::Arc::clone(&rig.sessions),
            None,
            SessionDefaults {
                cwd: std::env::temp_dir().to_string_lossy().into_owned(),
                choice: SessionChoice::agent(DEFAULT_AGENT),
            },
        ));
        let turn = RouteAppTurn {
            messages,
            pool: rig.pool.clone(),
            input: ConverseInput {
                text: "status?".to_owned(),
                mentions: Vec::new(),
                request_id: "app-1".to_owned(),
                question_id: None,
            },
            adapter: ChannelProvider::DESKTOP,
        };
        rig.pool.close().await;
        let scope = ConversationScope {
            project_id: None,
            channel_key: String::new(),
        };
        let fault = turn.converse(&scope, "status?").await.unwrap_err();
        assert_eq!(fault.code(), "MHC_NOT_RUNNING", "{fault:?}");
    }
}
