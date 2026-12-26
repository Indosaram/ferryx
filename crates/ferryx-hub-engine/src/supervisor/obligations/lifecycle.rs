//! How an owner request ends, the same on every surface.
//!
//! A request is answered by an answer that reached the owner or by a silence the supervisor
//! chose, by nothing else. Its answer is a `chat_outbox` row linked to the request, and the
//! delivery of that row is what closes it (the triggers of migration 0940), whoever posts the
//! row and however much later. A failed turn tells the owner once and runs again by itself; a
//! turn cut off by a crash, a restart or a dropped connection runs again the same way.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::{Continuation, OwnerLanguage, STOPPED, UNANSWERED};
use crate::chat::adapter::adapter_for;
use crate::chat::reply::{self, PostedMessage};
use crate::chat::session::SessionKey;
use crate::chat::transcript;
use crate::error::{HubError, Result};
use crate::storage::WriteTx as _;
use crate::supervisor::questions::{self, Spot, TurnEnded};
use crate::supervisor::{transcript as app_transcript, SupervisorRuntime};
use crate::supervisor_chat;

/// Status of a request whose answer is queued: its delivery settles it.
const ANSWERING: &str = "answering";
/// Status of a request whose turn failed; `retry_at` says when it runs again, if it does.
pub const FAILED: &str = "failed";
/// Status of a request the owner was told to send another way: nobody continues it.
pub const REFUSED: &str = "refused";

/// Waits before a failed turn runs again. After the last one the owner is asked to resend.
const RETRY_MINUTES: [i64; 5] = [1, 5, 15, 30, 60];
/// How old a request may be and still run again.
const RETRY_WINDOW_HOURS: i64 = 24;
/// How long a claimed request waits for its turn to register before another pass takes it.
const CLAIM_MINUTES: i64 = 2;
const RESUME_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// How one owner turn ended.
#[derive(Debug, Clone, Copy)]
pub enum TurnEnd<'a> {
    /// What the owner reads as the answer.
    Answer(&'a str),
    /// The supervisor chose to say nothing.
    Silence,
    /// Nothing to post and no chosen silence: the lead continues.
    Nothing,
    /// The turn failed: `error` is recorded, `notice` is what the owner reads.
    Failed { error: &'a str, notice: &'a str },
    /// The hub cannot take this message as sent; the notice tells the owner what to do.
    Refused(&'a str),
    /// The owner stopped it.
    Stopped,
}

/// What a surface needs to run a request's turn again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resume {
    #[cfg(feature = "hub-slack")]
    Slack(Box<crate::chat::slack_turn::Admitted>),
    #[cfg(feature = "hub-slack")]
    Dashboard {
        key: SessionKey,
        request_id: String,
        text: String,
    },
    Telegram(crate::chat::telegram::OwnerText),
    Discord {
        inbound: Box<crate::chat::router::Inbound>,
        facts: crate::chat::discord_supervisor::MessageFacts,
        #[serde(default)]
        files: Vec<crate::chat::adapter::Attachment>,
    },
    /// A turn of any messenger of the adapter table, which knows how to run it again
    /// ([`crate::chat::adapter::ChannelAdapter::resume`]).
    Messenger {
        adapter: String,
        data: serde_json::Value,
    },
    App {
        adapter: String,
        input: crate::supervisor::transcript::ConverseInput,
    },
}

type RequestId = (String, String);

/// The requests a turn of this process is running or waiting to run, with how many hold each.
static RUNNING: LazyLock<Mutex<HashMap<RequestId, usize>>> = LazyLock::new(Default::default);

/// Holds a request as running in this process.
struct Running(RequestId);

impl Running {
    fn hold(id: RequestId) -> Self {
        *RUNNING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.clone())
            .or_default() += 1;
        Self(id)
    }

    fn held(id: &RequestId) -> bool {
        RUNNING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(id)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = running.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.0);
            }
        }
    }
}

/// One owner request while its turn runs. Dropped without [`Self::settle`] (the turn was cut
/// off), the request runs again.
pub struct OpenRequest {
    pool: SqlitePool,
    running: Running,
    recorded: bool,
}

impl OpenRequest {
    pub(super) fn hold(pool: &SqlitePool, adapter: &str, source_message_id: &str) -> Self {
        Self {
            pool: pool.clone(),
            running: Running::hold((adapter.to_owned(), source_message_id.to_owned())),
            recorded: false,
        }
    }

    /// The request is stored.
    pub(super) fn set_recorded(&mut self) {
        self.recorded = true;
    }

    /// Whether the request is durable, so a crash from here on runs it again.
    pub fn recorded(&self) -> bool {
        self.recorded
    }

    /// The turn left its queue and runs now.
    pub async fn started(&self) {
        let (adapter, source) = &self.running.0;
        super::note_status(&self.pool, adapter, source, "running").await;
    }

    /// Ends the turn. The answer or notice goes to `session` through the outbox; without one
    /// (the app reads its transcript) an answer is delivered as it is. Returns where it landed
    /// when it was posted now.
    pub async fn settle(
        &self,
        session: Option<&SessionKey>,
        end: TurnEnd<'_>,
    ) -> Option<PostedMessage> {
        settle(
            &self.pool,
            std::slice::from_ref(&self.running.0),
            session,
            end,
        )
        .await
    }
}

impl Continuation {
    /// Ends the continuation, and with it every request it covers.
    pub async fn settle(
        &self,
        pool: &SqlitePool,
        session: &SessionKey,
        end: TurnEnd<'_>,
    ) -> Option<PostedMessage> {
        settle(pool, &self.requests, Some(session), end).await
    }
}

async fn settle(
    pool: &SqlitePool,
    requests: &[RequestId],
    session: Option<&SessionKey>,
    end: TurnEnd<'_>,
) -> Option<PostedMessage> {
    let queued = match try_settle(pool, requests, session, end).await {
        Ok(queued) => queued,
        Err(error) => {
            tracing::error!(%error, ?requests, "an owner request was not settled");
            None
        }
    };
    if matches!(end, TurnEnd::Stopped) {
        Box::pin(show_reopened(pool)).await;
    }
    reply::post_queued(pool, queued?, session?).await
}

/// Shows the owner again, once, each question that a turn gave back to him without a word (he
/// stopped it, or it failed for good in the app) while something newer hides it
/// ([`questions::take_hidden`]). It runs wherever either may have happened last: such a turn is
/// settled, the hub's answer to a command is stored, and in each pass of [`resume_forever`] for
/// what a crash or a late delivery left.
pub(crate) async fn show_reopened(pool: &SqlitePool) {
    if let Err(error) = try_show_reopened(pool).await {
        tracing::warn!(%error, "a question that opened again was not shown");
    }
}

async fn try_show_reopened(pool: &SqlitePool) -> Result<()> {
    if !questions::any_unseen(pool).await? {
        return Ok(());
    }
    let mut tx = pool.begin_write().await?;
    let hidden = questions::take_hidden(&mut tx)
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    let (mut queued, mut app, mut chats, mut dashboard) = (Vec::new(), None, Vec::new(), false);
    for (spot, text) in hidden {
        let session = match spot {
            Spot::Messenger(session) => Some(session),
            Spot::Dashboard(key) => {
                transcript::record_in(&mut tx, &key.storage_key(), "assistant", &text).await?;
                dashboard = true;
                // A Slack session is also read in its thread.
                adapter_for(&key.platform)
                    .filter(|_| key.platform == crate::chat::slack::PLATFORM)
                    .map(|slack| slack.notice_session(&key.channel_id, key.thread_id.clone()))
            }
            Spot::App => {
                app = Some(app_transcript::store_reopened(&mut tx, &text).await?);
                None
            }
            Spot::Chat(thread) => {
                chats.push(supervisor_chat::store_reopened(&mut tx, &thread, text).await?);
                continue;
            }
        };
        if let Some(session) = session {
            let id = reply::enqueue(&mut tx, &session, &text, true).await?;
            queued.push((id, session));
        }
    }
    tx.commit().await?;
    if dashboard {
        crate::dashboard_api::notify_messages_changed();
    }
    if let Some(request_id) = app {
        SupervisorRuntime::current()
            .changes()
            .announce_converse(&request_id);
    }
    for event in chats {
        // Without a listener there is nobody to tell.
        let _ = supervisor_chat::chat_bus().send(event);
    }
    for (id, session) in queued {
        reply::post_queued(pool, id, &session).await;
    }
    Ok(())
}

/// Records the end of the turn and queues what the owner reads, in one transaction.
async fn try_settle(
    pool: &SqlitePool,
    requests: &[RequestId],
    session: Option<&SessionKey>,
    end: TurnEnd<'_>,
) -> Result<Option<i64>> {
    let now = Utc::now();
    let mut tx = pool.begin_write().await?;
    let mut queued = None;
    match end {
        TurnEnd::Answer(text) => {
            if let Some(session) = session {
                queued = Some(reply::enqueue(&mut tx, session, text, true).await?);
            }
            for (adapter, source) in requests {
                sqlx::query(
                    "UPDATE owner_answer_obligations
                        SET answer_outbox_id = ?, turn_status = ?, delivery_state = ?,
                            answered_at = ?, last_error = NULL, retry_at = NULL
                      WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL",
                )
                .bind(queued)
                .bind(if queued.is_some() {
                    ANSWERING
                } else {
                    "answered"
                })
                .bind(if queued.is_some() {
                    "pending"
                } else {
                    "delivered"
                })
                .bind(queued.is_none().then(|| now.to_rfc3339()))
                .bind(adapter)
                .bind(source)
                .execute(&mut *tx)
                .await?;
            }
        }
        TurnEnd::Silence => {
            for (adapter, source) in requests {
                sqlx::query(
                    "UPDATE owner_answer_obligations
                        SET answered_at = ?, turn_status = 'answered',
                            delivery_state = 'delivered', last_error = NULL, retry_at = NULL
                      WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL",
                )
                .bind(now.to_rfc3339())
                .bind(adapter)
                .bind(source)
                .execute(&mut *tx)
                .await?;
            }
        }
        TurnEnd::Nothing | TurnEnd::Stopped | TurnEnd::Refused(_) => {
            if let (TurnEnd::Refused(notice), Some(session)) = (end, session) {
                queued = Some(reply::enqueue(&mut tx, session, notice, true).await?);
            }
            let status = match end {
                TurnEnd::Stopped => STOPPED,
                TurnEnd::Refused(_) => REFUSED,
                _ => UNANSWERED,
            };
            for (adapter, source) in requests {
                sqlx::query(
                    "UPDATE owner_answer_obligations SET turn_status = ?, retry_at = NULL
                      WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL",
                )
                .bind(status)
                .bind(adapter)
                .bind(source)
                .execute(&mut *tx)
                .await?;
            }
        }
        TurnEnd::Failed { error, notice } => {
            let mut told = None;
            let mut asks = Vec::new();
            for (adapter, source) in requests {
                let row: Option<(i64, Option<String>, bool, String)> = sqlx::query_as(
                    "SELECT attempts, last_error, resume_json IS NOT NULL, language
                       FROM owner_answer_obligations
                      WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL",
                )
                .bind(adapter)
                .bind(source)
                .fetch_optional(&mut *tx)
                .await?;
                let (attempts, before, resumable, language) =
                    row.unwrap_or((0, None, false, String::new()));
                let started = started_line(&mut tx, adapter, source, &language).await?;
                let wait = usize::try_from(attempts)
                    .ok()
                    .and_then(|attempt| RETRY_MINUTES.get(attempt))
                    .filter(|_| resumable);
                let resend = started.is_none() && wait.is_none();
                // He is told once that it failed and once that the hub gave up.
                if before.is_none() || (resumable && wait.is_none()) {
                    told = Some(match (started, resumable, wait) {
                        (Some(started), true, Some(_)) => {
                            format!("{started}\n{}", retry_line(&language))
                        }
                        (Some(started), _, _) => started,
                        (None, true, Some(_)) => format!("{notice}\n{}", retry_line(&language)),
                        (None, true, None) => format!("{notice}\n{}", gave_up_line(&language)),
                        (None, false, _) => notice.to_owned(),
                    });
                }
                sqlx::query(
                    "UPDATE owner_answer_obligations
                        SET turn_status = ?, last_error = ?, retry_at = ?
                      WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL",
                )
                .bind(FAILED)
                .bind(crate::outbound_redact::redact(error))
                .bind(wait.map(|minutes| (now + chrono::Duration::minutes(*minutes)).to_rfc3339()))
                .bind(adapter)
                .bind(source)
                .execute(&mut *tx)
                .await?;
                let ended = match wait {
                    Some(_) => TurnEnded::RunsAgain,
                    None => given_up(&mut tx, adapter, source, session).await?,
                };
                questions::settle_turn(&mut tx, adapter, source, ended).await?;
                if resend {
                    asks.extend(questions::answered_again(&mut tx, adapter, source).await?);
                }
            }
            if let Some(told) = told {
                queued = tell(&mut tx, requests, session, &told, &asks).await?;
            }
        }
    }
    // No turn of these messages runs again, so none finishes an answer they left without work.
    let ended = match end {
        TurnEnd::Answer(_) | TurnEnd::Silence => Some(TurnEnded::Completed),
        TurnEnd::Stopped => Some(TurnEnded::Stopped),
        TurnEnd::Nothing | TurnEnd::Refused(_) => Some(TurnEnded::Cut),
        TurnEnd::Failed { .. } => None,
    };
    if let Some(ended) = ended {
        for (adapter, source) in requests {
            questions::settle_turn(&mut tx, adapter, source, ended).await?;
        }
    }
    tx.commit().await?;
    Ok(queued)
}

/// Gives the owner the failure notice `told` of `requests`: queued for `session`, and stored in the
/// transcript of the dashboard session a message was typed in. He may read it as "send it again",
/// so it shows the questions `asks` that the failed messages were for, and what he sends next
/// answers them. Returns what it queued.
async fn tell(
    conn: &mut SqliteConnection,
    requests: &[RequestId],
    session: Option<&SessionKey>,
    told: &str,
    asks: &[String],
) -> Result<Option<i64>> {
    for (adapter, source) in requests {
        let Some(key) = dashboard_key(conn, adapter, source).await? else {
            continue;
        };
        let key: SessionKey =
            serde_json::from_str(&key).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        // A stored message shows a question by its text.
        let mut text = told.to_owned();
        for question_id in asks {
            text.push_str("\n\n");
            text.push_str(&questions::render_stored(conn, question_id).await?);
        }
        transcript::record_in(conn, &key.storage_key(), "assistant", &text).await?;
    }
    let Some(session) = session else {
        return Ok(None);
    };
    let asks = serde_json::json!(asks).to_string();
    let queued = reply::enqueue_showing(conn, session, told, true, &asks).await?;
    Ok(Some(queued))
}

/// The stored key of the dashboard session the message of a request was typed in.
async fn dashboard_key(
    conn: &mut SqliteConnection,
    adapter: &str,
    source_message_id: &str,
) -> sqlx::Result<Option<String>> {
    let key: Option<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(resume_json, '$.dashboard.key') FROM owner_answer_obligations
          WHERE adapter = ? AND source_message_id = ?",
    )
    .bind(adapter)
    .bind(source_message_id)
    .fetch_optional(conn)
    .await?;
    Ok(key.flatten())
}

/// How the turn of a request that failed and does not run again ended for its questions. Where
/// [`tell`] has no place for a notice, as in the app, only [`show_reopened`] shows the question the
/// request was for.
async fn given_up(
    conn: &mut SqliteConnection,
    adapter: &str,
    source_message_id: &str,
    session: Option<&SessionKey>,
) -> sqlx::Result<TurnEnded> {
    let dashboard = dashboard_key(conn, adapter, source_message_id).await?;
    Ok(match (session, dashboard) {
        (None, None) => TurnEnded::Stopped,
        _ => TurnEnded::Cut,
    })
}

fn retry_line(language: &str) -> &'static str {
    match OwnerLanguage::from_code(language) {
        OwnerLanguage::Korean => "다시 보내지 않으셔도 돼요. 제가 이어서 다시 시도할게요.",
        OwnerLanguage::English => "No need to resend it: I'll try again by myself.",
    }
}

fn gave_up_line(language: &str) -> &'static str {
    match OwnerLanguage::from_code(language) {
        OwnerLanguage::Korean => "여러 번 다시 시도했지만 답하지 못했어요. 다시 보내 주세요.",
        OwnerLanguage::English => {
            "I tried several times and could not answer. Please send it again."
        }
    }
}

/// What the owner reads in place of a notice that asks him to resend when his message had already
/// registered work: which goals it did.
pub(in crate::supervisor) async fn started_line(
    conn: &mut SqliteConnection,
    adapter: &str,
    source_message_id: &str,
    language: &str,
) -> sqlx::Result<Option<String>> {
    let goals: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT goal_id FROM supervisor_requests
          WHERE source_adapter || ':' || source_message_id = ?1
             OR substr(source_adapter || ':' || source_message_id, 1, length(?1) + 1) = ?1 || '#'",
    )
    .bind(questions::request_source(adapter, source_message_id))
    .fetch_all(conn)
    .await?;
    if goals.is_empty() {
        return Ok(None);
    }
    let goals = goals.join(", ");
    Ok(Some(match OwnerLanguage::from_code(language) {
        OwnerLanguage::Korean => format!(
            "답은 만들지 못했지만 이 메시지로 이미 등록한 작업이 있어요: {goals}. 다시 보내지 마세요."
        ),
        OwnerLanguage::English => format!(
            "I could not answer, but this message already registered work: {goals}. Do not send it again."
        ),
    }))
}

/// One request whose turn runs again now.
pub struct Due {
    pub resume: Resume,
    _running: Running,
}

/// Ends every request that would run again but may not: its last attempt was cut off, or it
/// waited past the retry window (a hub that was down for a day). The owner is asked to resend.
async fn give_up_spent(pool: &SqlitePool, now: DateTime<Utc>) -> Result<()> {
    let spent: Vec<super::Obligation> = sqlx::query_as(
        "SELECT * FROM owner_answer_obligations
          WHERE answered_at IS NULL AND resume_json IS NOT NULL
            AND turn_status IN (?, 'queued', 'running')
            AND julianday(retry_at) <= julianday(?)
            AND (attempts >= ? OR julianday(admitted_at) <= julianday(?))
          ORDER BY id",
    )
    .bind(FAILED)
    .bind(now.to_rfc3339())
    .bind(RETRY_MINUTES.len() as i64)
    .bind((now - chrono::Duration::hours(RETRY_WINDOW_HOURS)).to_rfc3339())
    .fetch_all(pool)
    .await?;
    for request in spent {
        let id = (request.adapter.clone(), request.source_message_id.clone());
        if Running::held(&id) {
            continue;
        }
        let session = super::chat_session(&request);
        let queued = async {
            let mut tx = pool.begin_write().await?;
            sqlx::query(
                "UPDATE owner_answer_obligations
                    SET turn_status = ?, retry_at = NULL,
                        last_error = COALESCE(last_error, 'the turn was cut off')
                  WHERE id = ? AND answered_at IS NULL",
            )
            .bind(FAILED)
            .bind(request.id)
            .execute(&mut *tx)
            .await?;
            let ended = given_up(&mut tx, &id.0, &id.1, session.as_ref()).await?;
            questions::settle_turn(&mut tx, &id.0, &id.1, ended).await?;
            let started = started_line(&mut tx, &id.0, &id.1, &request.language).await?;
            let asks = match started {
                None => questions::answered_again(&mut tx, &id.0, &id.1).await?,
                Some(_) => None,
            };
            let asks: Vec<String> = asks.into_iter().collect();
            let told = started.unwrap_or_else(|| gave_up_line(&request.language).to_owned());
            let requests = std::slice::from_ref(&id);
            let queued = tell(&mut tx, requests, session.as_ref(), &told, &asks).await?;
            tx.commit().await?;
            Result::Ok(queued)
        }
        .await?;
        crate::dashboard_api::notify_messages_changed();
        if let (Some(queued), Some(session)) = (queued, &session) {
            reply::post_queued(pool, queued, session).await;
        }
        Box::pin(show_reopened(pool)).await;
    }
    Ok(())
}

/// Takes back what the turns a dead hub process cut off had asked, before the owner can answer a
/// question no reply showed him. Their requests run again ([`take_due`]) and ask anew.
pub(super) async fn settle_cut_off(pool: &SqlitePool) -> Result<()> {
    let rows: Vec<RequestId> = sqlx::query_as(
        "SELECT adapter, source_message_id FROM owner_answer_obligations
          WHERE answered_at IS NULL AND resume_json IS NOT NULL
            AND turn_status IN ('queued', 'running')",
    )
    .fetch_all(pool)
    .await?;
    for id in rows.into_iter().filter(|id| !Running::held(id)) {
        let mut tx = pool.begin_write().await?;
        questions::settle_turn(&mut tx, &id.0, &id.1, TurnEnded::RunsAgain).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Claims every request whose turn has to run again: a failed one whose wait is over, and one
/// left queued or running that no turn of this process holds. Each claim counts an attempt.
pub async fn take_due(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<Due>> {
    give_up_spent(pool, now).await?;
    let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, adapter, source_message_id, resume_json FROM owner_answer_obligations
          WHERE answered_at IS NULL AND resume_json IS NOT NULL
            AND turn_status IN (?, 'queued', 'running')
            AND julianday(retry_at) <= julianday(?) AND julianday(admitted_at) > julianday(?)
          ORDER BY id",
    )
    .bind(FAILED)
    .bind(now.to_rfc3339())
    .bind((now - chrono::Duration::hours(RETRY_WINDOW_HOURS)).to_rfc3339())
    .fetch_all(pool)
    .await?;
    let mut due = Vec::new();
    for (id, adapter, source, resume) in rows {
        let key = (adapter, source);
        if Running::held(&key) {
            continue;
        }
        let running = Running::hold(key);
        let claimed = sqlx::query(
            "UPDATE owner_answer_obligations
                SET turn_status = 'queued', attempts = attempts + 1, retry_at = ?
              WHERE id = ? AND answered_at IS NULL AND attempts < ?",
        )
        .bind((now + chrono::Duration::minutes(CLAIM_MINUTES)).to_rfc3339())
        .bind(id)
        .bind(RETRY_MINUTES.len() as i64)
        .execute(pool)
        .await?
        .rows_affected();
        if claimed == 0 {
            continue;
        }
        match serde_json::from_str(&resume) {
            Ok(resume) => due.push(Due {
                resume,
                _running: running,
            }),
            Err(error) => {
                tracing::error!(%error, obligation_id = id, "an owner request cannot be run again")
            }
        }
    }
    Ok(due)
}

/// Runs unanswered owner requests again for as long as the hub generation lives. Nothing is
/// claimed while no engine can take a turn, so requests wait for the next engine launch
/// without using up their attempts.
pub async fn resume_forever(
    pool: SqlitePool,
    control: Arc<dyn crate::agent_control::AgentControl>,
) {
    let mut ticks = tokio::time::interval(RESUME_EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if !crate::holder::is_holder_now() {
            continue;
        }
        if let Err(error) = settle_cut_off(&pool).await {
            tracing::warn!(%error, "questions of cut-off turns were not taken back");
            continue;
        }
        // Before any request is claimed: the turn that answered the question finds it open.
        match questions::reopen_unsourced(&pool).await {
            Ok(0) => {}
            Ok(opened) => tracing::info!(opened, "questions an older hub left unfinished are open"),
            Err(error) => {
                tracing::warn!(%error, "unfinished answers of an older hub were not opened again");
                continue;
            }
        }
        if let Err(error) = questions::link_older_posts(&pool).await {
            tracing::warn!(%error, "questions of an older hub were not linked to their messages");
            continue;
        }
        show_reopened(&pool).await;
        if crate::chat::owner_turn::Engine::Installed
            .resolve()
            .is_none()
        {
            continue;
        }
        let due = match take_due(&pool, Utc::now()).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "unanswered owner requests were not read");
                continue;
            }
        };
        for due in due {
            let (pool, control) = (pool.clone(), control.clone());
            crate::running_bot::spawn(async move { run_again(&pool, control, due).await });
        }
    }
}

pub async fn run_again(
    pool: &SqlitePool,
    control: Arc<dyn crate::agent_control::AgentControl>,
    due: Due,
) {
    match due.resume {
        #[cfg(feature = "hub-slack")]
        Resume::Slack(admitted) => {
            crate::chat::slack_turn::resume(pool, *admitted).await;
        }
        #[cfg(feature = "hub-slack")]
        Resume::Dashboard {
            key,
            request_id,
            text,
        } => {
            crate::chat::slack_supervisor::run_dashboard(pool, &key, &request_id, &text).await;
        }
        Resume::Telegram(message) => {
            crate::chat::telegram::resume(pool, control, &message).await;
        }
        Resume::Discord {
            inbound,
            facts,
            files,
        } => {
            crate::chat::discord_supervisor::resume(pool, &inbound, facts, &files).await;
        }
        Resume::Messenger { adapter, data } => match crate::chat::adapter::adapter_for(&adapter) {
            Some(messenger) => messenger.resume(pool, control, data).await,
            None => tracing::warn!(%adapter, "a stored turn names no messenger of this build"),
        },
        Resume::App { adapter, input } => {
            crate::supervisor::transcript::resume(pool, &adapter, &input).await;
        }
    }
}
