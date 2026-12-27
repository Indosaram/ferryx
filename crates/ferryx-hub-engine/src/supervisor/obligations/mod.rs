//! Durable per-message obligations to answer an owner in the originating conversation.
//!
//! One rule on every surface (Slack, Discord, Telegram, the app and its CLI/MCP/phone
//! callers), after Dori and Cataly:
//!
//! - **Read receipt and first answer.** The adapter reacts to the owner's message (an "eyes"
//!   reaction, or Telegram's typing action where reactions are not available) and opens an
//!   obligation. A message nothing answered within 60 seconds gets a holding line, at most three,
//!   one a minute, inside the first 30 minutes.
//! - **Holding lines read like a person wrote them.** In the owner's language (detected from the
//!   request; Korean by default), they say what is happening: the goal and the step it is at, or
//!   that the supervisor is still thinking. Never a raw status name.
//! - **Progress while work runs.** Once the holding lines are done (the owner was answered, or
//!   all three went out) and the request admitted a goal that is still running, its thread gets
//!   a progress line every 15 minutes until the goal settles, never more than one per 15
//!   minutes per thread.
//! - **The lead never stops with open requests.** When a lead turn settles and requests in the
//!   same conversation are still unanswered, the turn continues once with a notice listing at
//!   most five of them (and how many more). A request causes at most three continuations,
//!   requests older than 30 minutes are dropped from the notice, and only the 200 newest
//!   obligations count.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::time::{sleep_until, Instant};

use super::transcript::HOLDING_PREFIX;

mod lifecycle;
#[cfg(any(test, feature = "test-support"))]
pub use lifecycle::run_again;
pub use lifecycle::show_reopened;
pub(super) use lifecycle::started_line;
pub use lifecycle::{resume_forever, take_due, Due, OpenRequest, Resume, TurnEnd, FAILED, REFUSED};

const HOLDING_AFTER_SECS: i64 = 60;
const REMINDER_LIMIT: i64 = 3;
/// The holding window: a request still unanswered after it is past its SLA
/// (`role_health::owner_turns` alerts the owner about it).
pub const REMINDER_WINDOW_SECS: i64 = 30 * 60;
/// Dori: while work runs, its thread gets a progress line every 15 minutes.
const PROGRESS_EVERY_SECS: i64 = 15 * 60;
/// A progress phase is re-armed after a restart only for requests this recent.
const PROGRESS_REARM_SECS: i64 = 24 * 60 * 60;
/// Cataly discord-outbound rule 35: at most 5 requests in a continuation notice.
pub const NOTICE_LIMIT: usize = 5;
/// Cataly rule 35: each request causes at most 3 continuations.
pub const CONTINUATION_LIMIT: i64 = 3;
/// Cataly rule 34: only the 200 newest obligations count.
pub const KEEP_NEWEST: i64 = 200;
/// The first characters of a request kept for the continuation notice (Cataly: 500 units).
const REQUEST_TEXT_CHARS: usize = 500;
/// A request quoted in the continuation notice is cut to this many characters.
const NOTICE_QUOTE_CHARS: usize = 160;
/// A goal title in a holding or progress line is cut to this many characters.
const TITLE_CHARS: usize = 80;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Obligation {
    pub id: i64,
    pub adapter: String,
    pub conversation_id: String,
    pub source_message_id: String,
    pub channel_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_status: String,
    pub admitted_at: String,
    pub reminded_count: i64,
    pub last_reminded_at: Option<String>,
    pub answered_at: Option<String>,
    pub delivery_state: String,
    pub last_error: Option<String>,
    pub language: String,
    pub request_text: String,
    pub continuations: i64,
    pub last_progress_at: Option<String>,
}

impl Obligation {
    /// Whether a turn still owes the owner its answer: not answered, not queued for delivery,
    /// not failed (he was told), refused or stopped.
    fn awaits_turn(&self) -> bool {
        self.answered_at.is_none()
            && matches!(self.turn_status.as_str(), "queued" | "running" | UNANSWERED)
    }
}

/// The language the owner wrote a request in. Holding and progress lines answer in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerLanguage {
    Korean,
    English,
}

impl OwnerLanguage {
    /// Korean when the text has any Hangul, English when it is Latin letters with none; every
    /// other text (empty, emoji, another script) is this owner's default, Korean. Slack mention
    /// markup (`<@U123>`) and links are not words and are skipped.
    pub fn detect(text: &str) -> Self {
        let mut hangul = 0usize;
        let mut latin = 0usize;
        let mut markup = false;
        for c in text.chars() {
            match c {
                '<' => markup = true,
                '>' => markup = false,
                _ if markup => {}
                '\u{AC00}'..='\u{D7A3}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' => {
                    hangul += 1
                }
                c if c.is_ascii_alphabetic() => latin += 1,
                _ => {}
            }
        }
        if hangul == 0 && latin >= 2 {
            Self::English
        } else {
            Self::Korean
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Korean => "ko",
            Self::English => "en",
        }
    }

    pub fn from_code(code: &str) -> Self {
        if code.eq_ignore_ascii_case("en") {
            Self::English
        } else {
            Self::Korean
        }
    }
}

/// The goal a request admitted, as a holding or progress line names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalProgress {
    pub title: String,
    pub run_state: String,
    /// A degraded goal's launch hold as it stands now ([`crate::supervisor::current_launch_hold`]).
    pub hold: Option<crate::supervisor::LaunchHold>,
}

impl GoalProgress {
    /// The launch hold of a degraded goal: waiting on setup or failed, never running.
    fn launch_hold(&self) -> Option<crate::supervisor::LaunchHold> {
        if self.run_state != "degraded" {
            return None;
        }
        self.hold.clone()
    }

    /// Work is still running: not settled, held, paused or cancelled.
    pub fn active(&self) -> bool {
        matches!(
            self.run_state.as_str(),
            "ready"
                | "dispatching"
                | "running"
                | "waiting_children"
                | "waiting_event"
                | "verifying"
        )
    }
}

/// What the goal is doing now, as a sentence ending (never the run-state name).
fn step_phrase(language: OwnerLanguage, run_state: &str) -> &'static str {
    match (language, run_state) {
        (OwnerLanguage::Korean, "ready" | "dispatching") => "작업자에게 넘기고 있어요",
        (OwnerLanguage::Korean, "running") => "작업자가 진행하고 있어요",
        (OwnerLanguage::Korean, "waiting_children") => "나눠 맡긴 작업이 끝나기를 기다리고 있어요",
        (OwnerLanguage::Korean, "waiting_event") => "결과가 오기를 기다리고 있어요",
        (OwnerLanguage::Korean, "awaiting_owner") => "확인을 기다리고 있어요",
        (OwnerLanguage::Korean, "verifying") => "결과를 검증하고 있어요",
        (OwnerLanguage::Korean, "paused") => "잠시 멈춰 있어요",
        (OwnerLanguage::Korean, "degraded") => "문제가 생겨 멈춰 있어요",
        (OwnerLanguage::Korean, "delivery_uncertain") => "전달됐는지 확인하고 있어요",
        (OwnerLanguage::Korean, _) => "진행하고 있어요",
        (OwnerLanguage::English, "ready" | "dispatching") => "it is being handed to a worker",
        (OwnerLanguage::English, "running") => "a worker is on it",
        (OwnerLanguage::English, "waiting_children") => "it is waiting for the parts it handed out",
        (OwnerLanguage::English, "waiting_event") => "it is waiting for a result",
        (OwnerLanguage::English, "awaiting_owner") => "it is waiting for your confirmation",
        (OwnerLanguage::English, "verifying") => "its result is being verified",
        (OwnerLanguage::English, "paused") => "it is on hold for now",
        (OwnerLanguage::English, "degraded") => "it hit a problem and stopped",
        (OwnerLanguage::English, "delivery_uncertain") => "its delivery is being confirmed",
        (OwnerLanguage::English, _) => "it is in progress",
    }
}

fn short(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut cut: String = flat.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The holding line of an owner message nothing has answered yet: what is happening, in the
/// owner's language. `turn_status` is the obligation's own status (`queued` while the message
/// waits behind another turn); `goal` is the work the message admitted, when it did.
pub fn holding_line(
    language: OwnerLanguage,
    turn_status: &str,
    goal: Option<&GoalProgress>,
) -> String {
    if let Some(goal) = goal.filter(|goal| !goal.title.trim().is_empty()) {
        let title = short(&goal.title, TITLE_CHARS);
        if let Some(hold) = goal.launch_hold() {
            let line = hold.owner_line_in(language == OwnerLanguage::Korean);
            return match language {
                OwnerLanguage::Korean => format!("'{title}' 작업: {line}"),
                OwnerLanguage::English => format!("'{title}': {line}"),
            };
        }
        let step = step_phrase(language, &goal.run_state);
        return match language {
            OwnerLanguage::Korean => {
                format!("'{title}' 작업은 지금 {step}. 끝나면 여기에 알려드릴게요.")
            }
            OwnerLanguage::English => {
                format!("'{title}': {step}. I'll post here when it is done.")
            }
        };
    }
    match (language, turn_status) {
        (OwnerLanguage::Korean, "queued") => {
            "메시지 받았어요. 앞의 대화를 마치는 대로 바로 답할게요.".to_owned()
        }
        (OwnerLanguage::Korean, _) => "생각 중이에요. 정리되는 대로 바로 답할게요.".to_owned(),
        (OwnerLanguage::English, "queued") => {
            "Got your message. I'll answer as soon as the conversation ahead of it is done."
                .to_owned()
        }
        (OwnerLanguage::English, _) => {
            "Still thinking about it. I'll answer as soon as I have it.".to_owned()
        }
    }
}

/// The 15-minute progress line of a goal that is still running.
pub fn progress_line(language: OwnerLanguage, goal: &GoalProgress) -> String {
    let title = short(&goal.title, TITLE_CHARS);
    let step = step_phrase(language, &goal.run_state);
    match (language, title.is_empty()) {
        (OwnerLanguage::Korean, false) => format!("진행 상황: '{title}' 작업은 지금 {step}."),
        (OwnerLanguage::Korean, true) => format!("진행 상황: 맡기신 작업은 지금 {step}."),
        (OwnerLanguage::English, false) => format!("Progress on '{title}': {step}."),
        (OwnerLanguage::English, true) => format!("Progress on your request: {step}."),
    }
}

#[async_trait]
pub trait ObligationNotifier: Send + Sync {
    async fn send_holding(&self, ob: &Obligation, text: &str) -> crate::error::Result<bool>;
    async fn wait_for(&self, duration: Duration) {
        sleep_until(Instant::now() + duration).await;
    }
}

pub async fn open_obligation(
    pool: &SqlitePool,
    adapter: &str,
    conversation_id: &str,
    source_message_id: &str,
    channel_id: Option<&str>,
    thread_id: Option<&str>,
) -> crate::error::Result<i64> {
    sqlx::query(
        "INSERT INTO owner_answer_obligations(adapter, conversation_id, source_message_id, channel_id, thread_id, admitted_at)
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(adapter, source_message_id) DO NOTHING",
    )
    .bind(adapter).bind(conversation_id).bind(source_message_id)
    .bind(channel_id).bind(thread_id).bind(Utc::now().to_rfc3339())
    .execute(pool).await?;
    Ok(sqlx::query_scalar(
        "SELECT id FROM owner_answer_obligations WHERE adapter = ? AND source_message_id = ?",
    )
    .bind(adapter)
    .bind(source_message_id)
    .fetch_one(pool)
    .await?)
}

/// One owner request an adapter admitted: where it came from and the owner's own words.
#[derive(Debug, Clone, Copy)]
pub struct OwnerRequest<'a> {
    pub adapter: &'a str,
    pub conversation_id: &'a str,
    pub source_message_id: &'a str,
    pub channel_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    /// What the owner wrote: the holding lines answer in its language and the continuation
    /// notice quotes its first 500 characters.
    pub text: &'a str,
    /// What running the turn again needs; `None` when it cannot run again.
    pub resume: Option<&'a Resume>,
}

/// What an owner request keeps of the message `text` (`request_text`).
pub fn kept_text(text: &str) -> String {
    text.trim().chars().take(REQUEST_TEXT_CHARS).collect()
}

/// [`open_obligation`] that also keeps the owner's words: the language the holding lines use
/// and the first 500 characters the continuation notice quotes.
pub async fn open_owner_request(
    pool: &SqlitePool,
    request: &OwnerRequest<'_>,
) -> crate::error::Result<i64> {
    let id = open_obligation(
        pool,
        request.adapter,
        request.conversation_id,
        request.source_message_id,
        request.channel_id,
        request.thread_id,
    )
    .await?;
    let text = kept_text(request.text);
    let resume = request
        .resume
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| crate::HubError::message(error.to_string()))?;
    sqlx::query(
        "UPDATE owner_answer_obligations
            SET language = ?, request_text = ?, resume_json = ?,
                retry_at = COALESCE(retry_at, admitted_at)
          WHERE id = ?",
    )
    .bind(OwnerLanguage::detect(request.text).code())
    .bind(text)
    .bind(resume)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Opens the owner request and arms its timer, whose lines go where the request came from. The
/// returned handle settles it. A failure to record it is logged: the turn still runs.
pub async fn open_and_arm(pool: &SqlitePool, request: &OwnerRequest<'_>) -> OpenRequest {
    let mut open = OpenRequest::hold(pool, request.adapter, request.source_message_id);
    match open_armed(pool, request).await {
        Ok(()) => open.set_recorded(),
        Err(error) => {
            tracing::error!(%error, adapter = request.adapter, "owner answer obligation was not recorded");
        }
    }
    open
}

async fn open_armed(pool: &SqlitePool, request: &OwnerRequest<'_>) -> crate::error::Result<()> {
    let id = open_owner_request(pool, request).await?;
    let attempts: i64 =
        sqlx::query_scalar("SELECT attempts FROM owner_answer_obligations WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await?;
    // The owner already heard about a request that runs again.
    if attempts > 0 {
        return Ok(());
    }
    let pool = pool.clone();
    crate::running_bot::spawn(async move {
        let notifier = Arc::new(OwnerChatNotifier(pool.clone()));
        if let Err(error) = run_obligation_timer(pool, id, notifier).await {
            tracing::error!(obligation_id = id, %error, "owner answer obligation timer failed");
        }
    });
    Ok(())
}

pub async fn update_status(
    pool: &SqlitePool,
    adapter: &str,
    source_message_id: &str,
    status: &str,
) -> crate::error::Result<()> {
    sqlx::query("UPDATE owner_answer_obligations SET turn_status = ? WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL")
        .bind(status).bind(adapter).bind(source_message_id).execute(pool).await?;
    Ok(())
}

/// [`update_status`] that logs instead of failing: a status is a hint for the holding line.
pub async fn note_status(pool: &SqlitePool, adapter: &str, source_message_id: &str, status: &str) {
    if let Err(error) = update_status(pool, adapter, source_message_id, status).await {
        tracing::error!(%error, adapter, "owner answer obligation status was not updated");
    }
}

/// Status of a request whose turn settled without a publishable answer: the lead's next
/// continuation lists it.
pub const UNANSWERED: &str = "unanswered";
/// Status of a request whose turn the owner stopped: nobody continues it.
pub const STOPPED: &str = "stopped";

async fn load(pool: &SqlitePool, id: i64) -> crate::error::Result<Option<Obligation>> {
    Ok(
        sqlx::query_as("SELECT * FROM owner_answer_obligations WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Answers a request outright, for tests that need an answered one.
#[cfg(any(test, feature = "test-support"))]
pub async fn mark_answered(
    pool: &SqlitePool,
    adapter: &str,
    source_message_id: &str,
) -> crate::error::Result<()> {
    sqlx::query("UPDATE owner_answer_obligations SET answered_at = ?, delivery_state = 'delivered', last_error = NULL WHERE adapter = ? AND source_message_id = ? AND answered_at IS NULL")
        .bind(Utc::now().to_rfc3339()).bind(adapter).bind(source_message_id).execute(pool).await?;
    Ok(())
}

/// Requests of the last day whose answer may not have reached the owner: the platform never
/// confirmed it (`uncertain`) or never took it (`failed`).
pub async fn undelivered_answers(pool: &SqlitePool) -> crate::error::Result<Vec<Obligation>> {
    Ok(sqlx::query_as(
        "SELECT * FROM owner_answer_obligations
          WHERE delivery_state IN ('uncertain', 'failed') AND answered_at IS NULL
            AND julianday(admitted_at) > julianday(?) ORDER BY admitted_at",
    )
    .bind((Utc::now() - chrono::Duration::days(1)).to_rfc3339())
    .fetch_all(pool)
    .await?)
}

/// The goal the obligation's request admitted, when it admitted one. Admission names a request
/// by its source message id, which is the obligation's own id (Slack, Telegram, Discord) or the
/// conversation and the id (`app:<request id>`).
pub async fn related_goal(
    pool: &SqlitePool,
    ob: &Obligation,
) -> crate::error::Result<Option<GoalProgress>> {
    let prefixed = format!("{}:{}", ob.conversation_id, ob.source_message_id);
    let row: Option<(Option<String>, String, Option<String>, String)> = sqlx::query_as(
        "SELECT l.title, g.run_state, g.state_detail, g.goal_id FROM supervisor_requests r
           JOIN supervisor_goals g ON g.goal_id = r.goal_id
           LEFT JOIN lanes l ON l.key = g.lane_key
          WHERE r.source_message_id IN (?, ?)
          ORDER BY r.id DESC LIMIT 1",
    )
    .bind(&ob.source_message_id)
    .bind(prefixed)
    .fetch_optional(pool)
    .await?;
    let Some((title, run_state, detail, goal_id)) = row else {
        return Ok(None);
    };
    let failed = <crate::supervisor::RunState as std::str::FromStr>::from_str(&run_state)
        .is_ok_and(|state| {
            crate::supervisor::run_queue::run_failed_for_good(state, detail.as_deref())
        });
    let hold = match detail.filter(|_| run_state == "degraded") {
        Some(detail) => crate::supervisor::current_launch_hold(pool, &goal_id, &detail)
            .await
            .map_err(|error| crate::error::HubError::message(error.to_string()))?,
        None => None,
    };
    Ok(Some(GoalProgress {
        title: title.unwrap_or_default(),
        // A run that failed for good asked nothing: it reads as a problem, not a confirmation.
        run_state: if failed {
            "degraded".to_owned()
        } else {
            run_state
        },
        hold,
    }))
}

/// The holding line of `ob` as it stands now.
async fn holding_text(pool: &SqlitePool, ob: &Obligation) -> String {
    let goal = related_goal(pool, ob).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the goal of an owner request was not read for its holding line");
        None
    });
    holding_line(
        OwnerLanguage::from_code(&ob.language),
        &ob.turn_status,
        goal.as_ref(),
    )
}

fn parse_time(raw: &str) -> crate::error::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| crate::error::HubError::message(error.to_string()))
}

pub async fn run_obligation_timer(
    pool: SqlitePool,
    id: i64,
    notifier: Arc<dyn ObligationNotifier>,
) -> crate::error::Result<()> {
    run_holding(&pool, id, notifier.as_ref()).await?;
    run_progress(&pool, id, notifier.as_ref()).await
}

/// Up to three holding lines, one a minute, while nothing answered the request.
async fn run_holding(
    pool: &SqlitePool,
    id: i64,
    notifier: &dyn ObligationNotifier,
) -> crate::error::Result<()> {
    loop {
        let Some(ob) = load(pool, id).await? else {
            return Ok(());
        };
        if !ob.awaits_turn() || ob.reminded_count >= REMINDER_LIMIT {
            return Ok(());
        }
        let admitted = parse_time(&ob.admitted_at)?;
        let mut deadline =
            admitted + chrono::Duration::seconds(HOLDING_AFTER_SECS * (ob.reminded_count + 1));
        if let Some(last) = &ob.last_reminded_at {
            // A timer re-armed after a restart never posts the lines it missed in one burst.
            deadline =
                deadline.max(parse_time(last)? + chrono::Duration::seconds(HOLDING_AFTER_SECS));
        }
        let cutoff = admitted + chrono::Duration::seconds(REMINDER_WINDOW_SECS);
        if deadline >= cutoff {
            return Ok(());
        }
        let remaining = deadline
            .signed_duration_since(Utc::now())
            .to_std()
            .unwrap_or_default();
        notifier
            .wait_for(remaining.max(Duration::from_millis(1)))
            .await;
        let Some(current) = load(pool, id).await? else {
            return Ok(());
        };
        if !current.awaits_turn() {
            return Ok(());
        }
        let now = Utc::now();
        if now >= cutoff {
            return Ok(());
        }
        // Claim the slot this timer waited for, not the one it reads after waking: an
        // overlapping timer that already posted it has advanced the count, and claiming the
        // advanced count would post the next line long before its deadline.
        let claimed = sqlx::query("UPDATE owner_answer_obligations SET reminded_count = reminded_count + 1, last_reminded_at = ? WHERE id = ? AND answered_at IS NULL AND reminded_count = ?")
            .bind(now.to_rfc3339()).bind(id).bind(ob.reminded_count).execute(pool).await?;
        if claimed.rows_affected() == 0 {
            return Ok(());
        }
        let text = holding_text(pool, &current).await;
        if !notifier.send_holding(&current, &text).await? {
            return Ok(());
        }
    }
}

/// The latest progress line posted in the obligation's thread, by any request there.
async fn thread_progress_at(
    pool: &SqlitePool,
    ob: &Obligation,
) -> crate::error::Result<Option<DateTime<Utc>>> {
    let latest: Option<String> = sqlx::query_scalar(
        "SELECT last_progress_at FROM owner_answer_obligations
          WHERE adapter = ? AND channel_id IS ? AND thread_id IS ? AND conversation_id = ?
            AND last_progress_at IS NOT NULL
          ORDER BY julianday(last_progress_at) DESC LIMIT 1",
    )
    .bind(&ob.adapter)
    .bind(&ob.channel_id)
    .bind(&ob.thread_id)
    .bind(&ob.conversation_id)
    .fetch_optional(pool)
    .await?;
    latest.as_deref().map(parse_time).transpose()
}

/// When the next progress line of `ob` is due: 15 minutes after the newest of its admission,
/// its last holding line, its answer, its last progress line and any progress line in its thread.
async fn progress_due(pool: &SqlitePool, ob: &Obligation) -> crate::error::Result<DateTime<Utc>> {
    let mut since = parse_time(&ob.admitted_at)?;
    for stamp in [&ob.last_reminded_at, &ob.answered_at, &ob.last_progress_at]
        .into_iter()
        .flatten()
    {
        since = since.max(parse_time(stamp)?);
    }
    if let Some(thread) = thread_progress_at(pool, ob).await? {
        since = since.max(thread);
    }
    Ok(since + chrono::Duration::seconds(PROGRESS_EVERY_SECS))
}

/// Dori: after the holding lines, a progress line every 15 minutes while the request's goal is
/// still running, and never more than one per 15 minutes per thread.
async fn run_progress(
    pool: &SqlitePool,
    id: i64,
    notifier: &dyn ObligationNotifier,
) -> crate::error::Result<()> {
    loop {
        let Some(ob) = load(pool, id).await? else {
            return Ok(());
        };
        // Still in the holding phase: a message nobody answered that has holding lines left.
        if ob.answered_at.is_none() && ob.reminded_count < REMINDER_LIMIT {
            let admitted = parse_time(&ob.admitted_at)?;
            let next =
                admitted + chrono::Duration::seconds(HOLDING_AFTER_SECS * (ob.reminded_count + 1));
            if next < admitted + chrono::Duration::seconds(REMINDER_WINDOW_SECS) {
                return Ok(());
            }
        }
        match related_goal(pool, &ob).await? {
            Some(goal) if goal.active() => {}
            _ => return Ok(()),
        }
        let due = progress_due(pool, &ob).await?;
        let remaining = due
            .signed_duration_since(Utc::now())
            .to_std()
            .unwrap_or_default();
        notifier
            .wait_for(remaining.max(Duration::from_millis(1)))
            .await;
        let Some(current) = load(pool, id).await? else {
            return Ok(());
        };
        let Some(goal) = related_goal(pool, &current)
            .await?
            .filter(GoalProgress::active)
        else {
            return Ok(());
        };
        let now = Utc::now();
        if now < progress_due(pool, &current).await? {
            // Another request in the thread posted in the meantime: wait for the next slot.
            continue;
        }
        let window_start = (now - chrono::Duration::seconds(PROGRESS_EVERY_SECS)).to_rfc3339();
        // Claim the thread's slot before posting: one line per 15 minutes per thread, however
        // many timers watch it.
        let claimed = sqlx::query(
            "UPDATE owner_answer_obligations SET last_progress_at = ?
              WHERE id = ? AND last_progress_at IS ?
                AND NOT EXISTS (
                    SELECT 1 FROM owner_answer_obligations o
                     WHERE o.adapter = ? AND o.channel_id IS ? AND o.thread_id IS ?
                       AND o.conversation_id = ?
                       AND o.last_progress_at IS NOT NULL
                       AND julianday(o.last_progress_at) > julianday(?))",
        )
        .bind(now.to_rfc3339())
        .bind(id)
        .bind(&current.last_progress_at)
        .bind(&current.adapter)
        .bind(&current.channel_id)
        .bind(&current.thread_id)
        .bind(&current.conversation_id)
        .bind(window_start)
        .execute(pool)
        .await?;
        if claimed.rows_affected() == 0 {
            continue;
        }
        let text = progress_line(OwnerLanguage::from_code(&current.language), &goal);
        if !notifier.send_holding(&current, &text).await? {
            return Ok(());
        }
    }
}

/// Writes a holding line into the app transcript, which is where every panel surface reads the
/// owner's conversation: the desktop app, the CLI, MCP and a paired phone all share it. Chat
/// obligations (Slack, Discord, Telegram) belong to their own notifier ([`OwnerChatNotifier`]).
#[derive(Clone)]
pub struct AppTranscriptNotifier(pub SqlitePool);

/// Adapters whose holding lines go to a chat, not to the app transcript.
fn is_chat_adapter(adapter: &str) -> bool {
    crate::chat::adapter::adapter_for(adapter).is_some()
}

#[async_trait]
impl ObligationNotifier for AppTranscriptNotifier {
    async fn send_holding(&self, ob: &Obligation, text: &str) -> crate::error::Result<bool> {
        if is_chat_adapter(&ob.adapter) {
            return Ok(false);
        }
        sqlx::query("INSERT INTO supervisor_app_transcript(role, text, evidence_json, request_id, created_at) VALUES('supervisor', ?, '[]', ?, ?)")
            .bind(text)
            .bind(format!("{HOLDING_PREFIX}{}:{}:{}:{}", ob.adapter, ob.source_message_id, ob.reminded_count + 1, Utc::now().timestamp_millis()))
            .bind(Utc::now().timestamp_millis())
            .execute(&self.0)
            .await?;
        Ok(true)
    }
}

/// The session an obligation's chat lines are queued under, as its messenger names it.
fn chat_session(ob: &Obligation) -> Option<crate::chat::session::SessionKey> {
    let channel = ob
        .channel_id
        .as_deref()
        .filter(|channel| !channel.is_empty())?;
    let adapter = crate::chat::adapter::adapter_for(&ob.adapter)?;
    Some(adapter.notice_session(channel, ob.thread_id.clone()))
}

/// Posts every obligation's holding and progress lines where its request came from: a Slack
/// thread, a Discord channel or thread, a Telegram chat, or the app transcript for every panel
/// surface. A chat line that is not posted at once is dropped, never retried: a later "still
/// thinking" could follow the answer it stood in for. The next slot posts a current line.
#[derive(Clone)]
pub struct OwnerChatNotifier(pub SqlitePool);

#[async_trait]
impl ObligationNotifier for OwnerChatNotifier {
    async fn send_holding(&self, ob: &Obligation, text: &str) -> crate::error::Result<bool> {
        match ob.adapter.as_str() {
            adapter if is_chat_adapter(adapter) => {
                let Some(session) = chat_session(ob) else {
                    return Ok(false);
                };
                let mut conn = self.0.acquire().await?;
                let asks = crate::chat::posts::STATUS_LINE;
                let id = crate::chat::reply::enqueue_showing(&mut conn, &session, text, true, asks)
                    .await?;
                drop(conn);
                if crate::chat::reply::post_queued(&self.0, id, &session)
                    .await
                    .is_none()
                {
                    sqlx::query(
                        "UPDATE chat_outbox SET cancelled_at = ?
                          WHERE id = ? AND delivered_at IS NULL AND cancelled_at IS NULL
                            AND send_uncertain_at IS NULL AND send_claim IS NULL",
                    )
                    .bind(Utc::now().to_rfc3339())
                    .bind(id)
                    .execute(&self.0)
                    .await?;
                }
                Ok(true)
            }
            _ => {
                AppTranscriptNotifier(self.0.clone())
                    .send_holding(ob, text)
                    .await
            }
        }
    }
}

/// Re-arms every open obligation, and the progress phase of answered requests whose goal is
/// still running. The returned set owns the timers: dropping or aborting its owner aborts them
/// all, so they end with the hub generation that armed them.
pub async fn reconstruct_pending_obligations(
    pool: &SqlitePool,
    notifier: Arc<dyn ObligationNotifier>,
) -> crate::error::Result<tokio::task::JoinSet<()>> {
    let now = Utc::now();
    let obligations: Vec<Obligation> = sqlx::query_as("SELECT * FROM owner_answer_obligations WHERE answered_at IS NULL AND turn_status IN ('queued', 'running', 'unanswered') AND reminded_count < ? ORDER BY admitted_at")
        .bind(REMINDER_LIMIT).fetch_all(pool).await?;
    let mut pending: Vec<Obligation> = obligations
        .into_iter()
        .filter(|ob| {
            DateTime::parse_from_rfc3339(&ob.admitted_at)
                .ok()
                .is_some_and(|at| {
                    now.signed_duration_since(at).num_seconds() < REMINDER_WINDOW_SECS
                })
        })
        .collect();
    let recent = (now - chrono::Duration::seconds(PROGRESS_REARM_SECS)).to_rfc3339();
    let progressing: Vec<Obligation> = sqlx::query_as(
        "SELECT * FROM owner_answer_obligations
          WHERE (answered_at IS NOT NULL OR reminded_count >= ?)
            AND julianday(admitted_at) > julianday(?)
          ORDER BY admitted_at",
    )
    .bind(REMINDER_LIMIT)
    .bind(recent)
    .fetch_all(pool)
    .await?;
    for ob in progressing {
        if related_goal(pool, &ob)
            .await?
            .is_some_and(|goal| goal.active())
        {
            pending.push(ob);
        }
    }
    let mut timers = tokio::task::JoinSet::new();
    for ob in pending {
        let pool = pool.clone();
        let notifier = notifier.clone();
        timers.spawn(crate::running_bot::carry(async move {
            if let Err(error) = run_obligation_timer(pool, ob.id, notifier).await {
                tracing::error!(obligation_id = ob.id, %error, "owner answer obligation timer failed");
            }
        }));
    }
    Ok(timers)
}

/// One continuation of a lead turn that settled with owner requests still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Continuation {
    /// The message the lead continues with.
    pub notice: String,
    /// The (adapter, source message id) of every request the notice covers; a delivered answer
    /// to the continuation answers all of them.
    pub requests: Vec<(String, String)>,
}

/// Cataly discord-outbound rule 35, for one conversation (and thread, where the adapter has
/// threads): when its lead turn settled and
/// requests there are still open, the turn continues once with a notice listing at most
/// [`NOTICE_LIMIT`] of them (newest first, quoted) and how many more exist. A request older
/// than 30 minutes, one that already caused [`CONTINUATION_LIMIT`] continuations, one outside the
/// [`KEEP_NEWEST`] newest obligations, one still waiting for its own turn, one the owner
/// stopped and one whose answer is in doubt (it may have reached the owner) are left out.
/// Every listed request counts one continuation.
pub async fn take_continuation(
    pool: &SqlitePool,
    adapter: &str,
    conversation_id: &str,
    thread_id: Option<&str>,
    now: DateTime<Utc>,
) -> crate::error::Result<Option<Continuation>> {
    let window_start = (now - chrono::Duration::seconds(REMINDER_WINDOW_SECS)).to_rfc3339();
    let open: Vec<Obligation> = sqlx::query_as(
        "SELECT * FROM owner_answer_obligations
          WHERE adapter = ? AND conversation_id = ? AND thread_id IS ? AND answered_at IS NULL
            AND turn_status = ? AND delivery_state <> 'uncertain' AND continuations < ?
            AND julianday(admitted_at) > julianday(?)
            AND id IN (SELECT id FROM owner_answer_obligations
                        ORDER BY julianday(admitted_at) DESC, id DESC LIMIT ?)
          ORDER BY julianday(admitted_at) DESC, id DESC",
    )
    .bind(adapter)
    .bind(conversation_id)
    .bind(thread_id)
    .bind(UNANSWERED)
    .bind(CONTINUATION_LIMIT)
    .bind(window_start)
    .bind(KEEP_NEWEST)
    .fetch_all(pool)
    .await?;
    if open.is_empty() {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    for ob in &open {
        sqlx::query(
            "UPDATE owner_answer_obligations SET continuations = continuations + 1 WHERE id = ?",
        )
        .bind(ob.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    for ob in open
        .iter()
        .filter(|ob| ob.continuations + 1 >= CONTINUATION_LIMIT)
    {
        tracing::info!(
            obligation_id = ob.id,
            "owner request reached its last lead continuation"
        );
    }
    Ok(Some(Continuation {
        notice: continuation_notice(&open),
        requests: open
            .iter()
            .map(|ob| (ob.adapter.clone(), ob.source_message_id.clone()))
            .collect(),
    }))
}

/// The notice text: at most [`NOTICE_LIMIT`] requests with their time and quoted text, then
/// `(+N more)`.
fn continuation_notice(open: &[Obligation]) -> String {
    let mut lines = vec![
        "[hub notice] Your last turn ended without answering these owner requests. Answer each \
         one now in this reply; if work is still running, say what it is doing and when it \
         will be done. Do not promise an answer later without giving one."
            .to_owned(),
    ];
    for ob in open.iter().take(NOTICE_LIMIT) {
        let at = DateTime::parse_from_rfc3339(&ob.admitted_at)
            .map(|at| at.with_timezone(&Utc).format("%H:%M UTC").to_string())
            .unwrap_or_else(|_| ob.admitted_at.clone());
        let quoted = short(&ob.request_text, NOTICE_QUOTE_CHARS);
        let quoted = if quoted.is_empty() {
            "(no text kept)".to_owned()
        } else {
            quoted
        };
        lines.push(format!(
            "- {at} {} {}: \"{quoted}\"",
            ob.adapter, ob.source_message_id
        ));
    }
    if open.len() > NOTICE_LIMIT {
        lines.push(format!("(+{} more)", open.len() - NOTICE_LIMIT));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests;
