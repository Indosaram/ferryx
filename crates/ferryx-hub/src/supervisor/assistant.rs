//! The project assistant's conversation and wake ledger (supervisor-project-assistant todo 3).
//!
//! Project wakes run in their own engine conversation, [`assistant_scope`]: channel
//! `"assistant"`, adapter [`ChannelProvider::System`], not owner-authored. The scope is separate
//! from the hub-event conversation ([`system_scope`]), so a wake never holds that conversation's
//! lock or mixes into its context, and like it, it is not an owner scope ([`is_owner_scope`]).
//!
//! Every model wake is one row of `supervisor_assistant_wakes`: [`begin_wake`] records why it ran
//! and the digest it saw, [`finish_wake`] how it ended, and [`fail_wake`] a failure together with
//! the time before which the project is not woken again (5 minutes, doubling per consecutive
//! failure, at most 4 hours). The daily caps count wakes and interrupts per owner-local day
//! ([`crate::locale`]).
//!
//! [`deliver`] enforces the speak policy on a wake's reply: only blockers and risks interrupt,
//! never in quiet hours and at most `maxInterruptsPerDay` times a day (the assistant settings);
//! everything else waits in `supervisor_assistant_brief_items` for the next brief, and a finding
//! the record already closed is never said again.
//!
//! [`AssistantLoop`] wakes the supervisor for a project only when the project changed (todo 6):
//! its digest hash differs from the last settled wake's, or a record follow-up came due since
//! then. A change found once the recheck interval (60 minutes, 240 in quiet hours, by default)
//! passed since that wake is the slow recheck's. The clock alone never wakes the model on a
//! schedule: the hash leaves out a session's time in its state, except that a live session
//! sitting in one state past 1 hour, and again past 4 hours, is a fact of the digest
//! ([`project_digest`], todo 13), so a stuck session wakes the project once per threshold and a
//! tick with nothing changed costs no model call.
//! One wake runs at a time, at most `maxWakesPerDay` a day, never while the supervisor is paused
//! or disabled, and a project whose last wake failed (or never ended) waits out its backoff.
//! The wake converses in [`assistant_scope`]
//! through [`AssistantWorkTools`], so its tool calls get the hub-event restrictions.
//!
//! [`AssistantBrief`] writes the Projects section of the owner's briefs (todo 9) with one
//! `[PROJECT_BRIEF]` turn in the same conversation, from the open record and the held brief
//! items, and only when there is something to say: a held item, or open blockers and risks that
//! differ from those the last delivered brief of the same kind (morning or extra window) was
//! written from (todo 12). A brief turn answered with silence counts as delivered (todo 14). The
//! secretary timer sends it.
//!
//! [`record_view`] is the owner's read of a project's record (`ferryx-cli supervisor assistant
//! record`); the owner's switch and limits are [`settings::set_assistant`].
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};

use super::app_work::{AppTurnGuard, AppWorkTools, OwnerChannel};
use super::pr_lane::PrLane;
use super::project_digest::{self, ProjectDigest, MAX_TEXT_CHARS as MAX_DIGEST_CHARS};
use super::project_record::{self, Kind};
use super::system_work::system_scope;
use super::{settings, ChannelProvider, SupervisorError, SupervisorRuntime};
use crate::chat::reply::is_explicit_silence;
use crate::lanes::kibitzer::NudgeClock;
use crate::meta::mhc_profile::ConversationScope;
use crate::meta::mhc_supervisor::{
    FleetSource, MhcSupervisor, SessionTools, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};
use crate::report_gate::state_hash;
use crate::secretary::deliver::{self as secretary_deliver, Delivery};
use crate::secretary::store as secretary_store;
use crate::secretary::{ProjectBrief, ProjectBriefKind, ProjectSection};
use crate::storage::WriteTx;

/// The conversation channel of project wakes.
pub const ASSISTANT_CHANNEL: &str = "assistant";

pub(crate) const ASSISTANT_TURNS: OwnerChannel = OwnerChannel {
    channel_key: Cow::Borrowed(ASSISTANT_CHANNEL),
    adapter: ChannelProvider::System,
    owner_authored: false,
};

/// The wait after the first failed wake of a project.
pub const FIRST_RETRY: TimeDelta = TimeDelta::minutes(5);
/// The longest wait after consecutive failed wakes.
pub const MAX_RETRY: TimeDelta = TimeDelta::hours(4);
/// Longest stored digest or reply hash.
pub const MAX_HASH_CHARS: usize = 128;
/// The first word of every wake message (the "Project assistant" prompt section).
pub const WAKE_TAG: &str = "[PROJECT_WAKE]";
/// The usage cause of a wake's engine call.
pub const WAKE_CAUSE: &str = "project_wake";
/// Longest "Changed since last wake" section of a wake message.
pub const MAX_CHANGE_CHARS: usize = 4_000;
/// How many times [`deliver`] tries to end a wake whose interrupt was sent once its brief
/// write failed.
const FINISH_ATTEMPTS: u32 = 3;
/// How often [`AssistantLoop::serve`] ticks without a [`nudge`].
pub const FALLBACK_TICK: std::time::Duration = std::time::Duration::from_secs(60);
/// The first word of every brief message (the "Project assistant" prompt section).
pub const BRIEF_TAG: &str = "[PROJECT_BRIEF]";
/// The usage cause of a brief's engine call.
pub const BRIEF_CAUSE: &str = "project_brief";
/// Most held brief items one brief carries; the rest wait for the next.
pub const MAX_BRIEF_ITEMS: usize = 30;
/// `secretary_state` key prefix of the inputs the last delivered (or silently answered) Projects
/// section of a brief kind was written from ([`briefed_key`]).
const BRIEFED_PREFIX: &str = "assistant-briefed:";

/// The process-wide wake of [`AssistantLoop::serve`]; a nudge with no tick waiting is kept for
/// the next one.
static NUDGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Asks the project assistant for a tick now: something a digest reads may have changed.
pub fn nudge() {
    NUDGED.notify_one();
}

/// The conversation scope of every project wake: no project, channel `"assistant"`.
pub fn assistant_scope() -> ConversationScope {
    ASSISTANT_TURNS.scope()
}

/// Whether a conversation carries the owner's own words: false for the hub-event and the
/// assistant conversations, whose text the hub wrote.
pub fn is_owner_scope(scope: &ConversationScope) -> bool {
    *scope != system_scope() && *scope != assistant_scope()
}

/// Why a project was woken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The project's digest changed.
    Change,
    /// A record entry's follow-up time came due.
    FollowUp,
    /// The digest changed after the recheck interval passed since the last settled wake.
    Recheck,
}

impl Cause {
    const ALL: [Cause; 3] = [Cause::Change, Cause::FollowUp, Cause::Recheck];

    pub fn as_str(self) -> &'static str {
        match self {
            Cause::Change => "change",
            Cause::FollowUp => "follow_up",
            Cause::Recheck => "recheck",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|cause| cause.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "assistant wake cause",
                value: value.to_string(),
            })
    }
}

/// How a wake ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing reached the owner.
    Silent,
    /// A finding was sent at once.
    Interrupt,
    /// Findings were held for the next brief.
    Brief,
    /// The turn failed; set only by [`fail_wake`].
    Failed,
}

impl Outcome {
    const ALL: [Outcome; 4] = [
        Outcome::Silent,
        Outcome::Interrupt,
        Outcome::Brief,
        Outcome::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Silent => "silent",
            Outcome::Interrupt => "interrupt",
            Outcome::Brief => "brief",
            Outcome::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Result<Self, SupervisorError> {
        Self::ALL
            .into_iter()
            .find(|outcome| outcome.as_str() == value)
            .ok_or_else(|| SupervisorError::Unknown {
                kind: "assistant wake outcome",
                value: value.to_string(),
            })
    }
}

/// One recorded wake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wake {
    pub id: i64,
    pub project_id: String,
    pub digest_hash: String,
    pub digest_text: String,
    pub cause: Cause,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub outcome: Option<Outcome>,
    pub reply_hash: Option<String>,
    /// Set by a failed wake: the project is not woken again before it.
    pub next_retry_at: Option<DateTime<Utc>>,
}

/// Wakes started on the owner-local day of `now`, across all projects.
pub async fn wakes_today(pool: &SqlitePool, now: DateTime<Utc>) -> Result<i64, SupervisorError> {
    let (start, end) = owner_day(now);
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_assistant_wakes
          WHERE started_at >= ? AND started_at < ?",
    )
    .bind(start)
    .bind(end)
    .fetch_one(pool)
    .await?)
}

/// Wakes that interrupted the owner, finished on the owner-local day of `now`.
pub async fn interrupts_today(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    let (start, end) = owner_day(now);
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_assistant_wakes
          WHERE outcome = 'interrupt' AND finished_at >= ? AND finished_at < ?",
    )
    .bind(start)
    .bind(end)
    .fetch_one(pool)
    .await?)
}

/// The newest wake of `project_id`, finished or not.
pub async fn last_wake(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Option<Wake>, SupervisorError> {
    let row: Option<WakeRow> = sqlx::query_as(
        "SELECT id, project_id, digest_hash, digest_text, cause, started_at, finished_at,
                outcome, reply_hash, next_retry_at
           FROM supervisor_assistant_wakes
          WHERE project_id = ?
          ORDER BY id DESC
          LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    row.map(wake_from).transpose()
}

/// Records a wake of `project_id` starting at `now` and returns its id.
pub async fn begin_wake(
    pool: &SqlitePool,
    project_id: &str,
    digest_hash: &str,
    digest_text: &str,
    cause: Cause,
    now: DateTime<Utc>,
) -> Result<i64, SupervisorError> {
    check_hash("digest hash", digest_hash)?;
    let chars = digest_text.chars().count();
    if chars > MAX_DIGEST_CHARS {
        return Err(SupervisorError::Invalid(format!(
            "a wake digest is at most {MAX_DIGEST_CHARS} characters, got {chars}"
        )));
    }
    let mut tx = pool.begin_write().await?;
    let known: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM supervisor_projects WHERE project_id = ?)")
            .bind(project_id)
            .fetch_one(&mut *tx)
            .await?;
    if !known {
        return Err(SupervisorError::NotFound {
            kind: "project",
            id: project_id.to_string(),
        });
    }
    let id = sqlx::query(
        "INSERT INTO supervisor_assistant_wakes(project_id, digest_hash, digest_text, cause,
             started_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(digest_hash)
    .bind(digest_text)
    .bind(cause.as_str())
    .bind(stamp(now))
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    tx.commit().await?;
    Ok(id)
}

/// Ends the in-flight wake `wake_id` with `outcome` (not [`Outcome::Failed`]: that is
/// [`fail_wake`]) and the hash of its reply.
pub async fn finish_wake(
    pool: &SqlitePool,
    wake_id: i64,
    outcome: Outcome,
    reply_hash: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    if outcome == Outcome::Failed {
        return Err(SupervisorError::Invalid(format!(
            "wake {wake_id} fails only through fail_wake"
        )));
    }
    if let Some(hash) = reply_hash {
        check_hash("reply hash", hash)?;
    }
    let mut tx = pool.begin_write().await?;
    end_wake(&mut tx, wake_id, outcome, reply_hash, now).await?;
    tx.commit().await?;
    Ok(())
}

/// Writes the end of the in-flight wake `wake_id` inside the caller's transaction.
async fn end_wake(
    conn: &mut SqliteConnection,
    wake_id: i64,
    outcome: Outcome,
    reply_hash: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    require_in_flight(conn, wake_id).await?;
    sqlx::query(
        "UPDATE supervisor_assistant_wakes
            SET finished_at = ?, outcome = ?, reply_hash = ?
          WHERE id = ? AND finished_at IS NULL",
    )
    .bind(stamp(now))
    .bind(outcome.as_str())
    .bind(reply_hash)
    .bind(wake_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Ends the in-flight wake `wake_id` as failed and returns the time before which its project is
/// not woken again: [`retry_delay`] of the project's failures in a row before this one.
pub async fn fail_wake(
    pool: &SqlitePool,
    wake_id: i64,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, SupervisorError> {
    let mut tx = pool.begin_write().await?;
    let project_id = require_in_flight(&mut tx, wake_id).await?;
    // Enough rows to reach MAX_RETRY; a longer streak waits the same.
    let earlier: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT outcome FROM supervisor_assistant_wakes
          WHERE project_id = ? AND id < ?
          ORDER BY id DESC
          LIMIT 8",
    )
    .bind(&project_id)
    .bind(wake_id)
    .fetch_all(&mut *tx)
    .await?;
    let failures = earlier
        .iter()
        .take_while(|outcome| outcome.as_deref() == Some(Outcome::Failed.as_str()))
        .count();
    let retry_at = now + retry_delay(failures as u32);
    sqlx::query(
        "UPDATE supervisor_assistant_wakes
            SET finished_at = ?, outcome = ?, next_retry_at = ?
          WHERE id = ? AND finished_at IS NULL",
    )
    .bind(stamp(now))
    .bind(Outcome::Failed.as_str())
    .bind(stamp(retry_at))
    .bind(wake_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(retry_at)
}

/// The finding tags a wake reply may start a line with (the "Project assistant" prompt section).
const FINDING_TAGS: [&str; 4] = ["blocker", "risk", "dependency", "opportunity"];
/// The kind of a reply's untagged text.
const UNTAGGED: &str = "note";

/// One finding of a wake reply: its tag and its text without the tag.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    tag: &'static str,
    text: String,
}

impl Finding {
    /// Blockers and risks may interrupt the owner; everything else waits for a brief.
    fn is_urgent(&self) -> bool {
        matches!(self.tag, "blocker" | "risk")
    }

    /// The record kind a closed entry must have to silence this finding by its text, or by a
    /// ref when it was closed as done (a declined ref silences any kind; a superseded entry none).
    fn record_kind(&self) -> Kind {
        match self.tag {
            "blocker" => Kind::Blocker,
            "risk" => Kind::Risk,
            _ => Kind::Note,
        }
    }

    fn line(&self) -> String {
        format!("[{}] {}", self.tag, self.text)
    }
}

/// Splits `reply` into findings at lines that start with a finding tag; an untagged line joins
/// the finding before it, and text before the first tag is a note.
fn findings(reply: &str) -> Vec<Finding> {
    let mut found: Vec<Finding> = Vec::new();
    for line in reply.lines() {
        match tagged(line) {
            Some((tag, text)) => found.push(Finding {
                tag,
                text: text.to_owned(),
            }),
            None => match found.last_mut() {
                Some(last) => {
                    last.text.push('\n');
                    last.text.push_str(line);
                }
                None => found.push(Finding {
                    tag: UNTAGGED,
                    text: line.to_owned(),
                }),
            },
        }
    }
    found
        .into_iter()
        .map(|finding| Finding {
            text: finding.text.trim().to_owned(),
            ..finding
        })
        .filter(|finding| !finding.text.is_empty())
        .collect()
}

/// The tag and the rest of a line starting (after an optional list bullet) with `[<tag>]`.
fn tagged(line: &str) -> Option<(&'static str, &str)> {
    let line = line
        .trim_start()
        .trim_start_matches(['-', '*', '_', '\u{2022}'])
        .trim_start();
    let rest = line.strip_prefix('[')?;
    let (tag, text) = rest.split_once(']')?;
    let tag = FINDING_TAGS
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(tag.trim()))?;
    // A markdown-bold tag, `**[blocker]** x`, closes its emphasis after the bracket.
    let text = text
        .strip_prefix("**")
        .or_else(|| text.strip_prefix("__"))
        .unwrap_or(text);
    Some((tag, text.trim()))
}

/// The session, PR and goal refs named in `text`, normalized as record evidence keys are, each
/// once, in order.
fn evidence_in(text: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| "()[]{}<>,.:;!?`'\"".contains(c));
        let Some(key) = project_record::evidence_key(word) else {
            continue;
        };
        let cited = ["session:", "pr:", "goal:"]
            .iter()
            .any(|prefix| key.starts_with(prefix));
        if cited && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Applies the speak policy to the (record-block-free) `reply` of the in-flight wake `wake_id`
/// of `project_id` and ends the wake with the outcome.
///
/// An explicit silence or an empty reply says nothing. A finding is dropped when the record
/// recently closed it ([`project_record::is_closed_finding`] over the session, PR and goal refs
/// its text names), the same rule [`project_record::apply`] keeps it out of the record by.
/// Blockers and risks are sent at once,
/// as one message, through the secretary delivery to the brief targets (`home_session` is the
/// owner's home chat session) under occurrence `assistant-<wake id>`, unless it is quiet hours
/// or the day's interrupts are spent. Every other finding becomes a brief item.
///
/// The brief items and the outcome are written together after the send. Once any target got
/// the message the result is [`Outcome::Interrupt`], never an error, even when another target
/// or the brief write fails (logged), so the caller never fails a wake the owner was sent and
/// the day's cap counts it. Ending the wake is then tried [`FINISH_ATTEMPTS`] times; a wake that
/// still cannot end is logged and stays in flight, which [`wake_cause`] backs off from.
pub async fn deliver(
    pool: &SqlitePool,
    wake_id: i64,
    project_id: &str,
    reply: &str,
    now: DateTime<Utc>,
    home_session: Option<&str>,
) -> Result<Outcome, SupervisorError> {
    let woken = require_in_flight(&mut *pool.acquire().await?, wake_id).await?;
    if woken != project_id {
        return Err(SupervisorError::Invalid(format!(
            "wake {wake_id} belongs to project {woken}, not {project_id}"
        )));
    }
    let reply = reply.trim();
    let reply_hash = (!reply.is_empty()).then(|| state_hash(reply));
    let mut urgent = Vec::new();
    let mut held = Vec::new();
    if !reply.is_empty() && !is_explicit_silence(reply) {
        for finding in findings(reply) {
            let closed = project_record::is_closed_finding(
                &mut *pool.acquire().await?,
                project_id,
                finding.record_kind(),
                &finding.text,
                &evidence_in(&finding.text),
                now,
            )
            .await?;
            if closed {
                continue;
            }
            if finding.is_urgent() {
                urgent.push(finding);
            } else {
                held.push(finding);
            }
        }
    }
    let mut interrupted = false;
    if !urgent.is_empty() {
        let limit = settings::load(pool)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?
            .assistant
            .max_interrupts_per_day;
        if !NudgeClock::default().is_quiet(now)
            && interrupts_today(pool, now).await? < i64::from(limit)
        {
            interrupt(pool, wake_id, &urgent, now, home_session).await?;
            interrupted = true;
        } else {
            urgent.append(&mut held);
            held = urgent;
        }
    }
    let outcome = if interrupted {
        Outcome::Interrupt
    } else if held.is_empty() {
        Outcome::Silent
    } else {
        Outcome::Brief
    };
    let reply_hash = reply_hash.as_deref();
    if let Err(error) = record(pool, wake_id, project_id, &held, outcome, reply_hash, now).await {
        if !interrupted {
            return Err(error);
        }
        tracing::warn!(%error, wake_id, "an interrupting wake's brief items were not written");
        end_interrupted(pool, wake_id, reply_hash, now).await;
    }
    Ok(outcome)
}

/// Ends wake `wake_id`, whose interrupt a target already got, as [`Outcome::Interrupt`], trying
/// [`FINISH_ATTEMPTS`] times; every failure is logged, and the wake is never failed.
async fn end_interrupted(
    pool: &SqlitePool,
    wake_id: i64,
    reply_hash: Option<&str>,
    now: DateTime<Utc>,
) {
    for attempt in 1..=FINISH_ATTEMPTS {
        match finish_wake(pool, wake_id, Outcome::Interrupt, reply_hash, now).await {
            Ok(()) => return,
            Err(error) => tracing::warn!(
                %error,
                wake_id,
                attempt,
                "an interrupting wake did not end; it stays in flight, never failed"
            ),
        }
    }
}

/// Writes `held` as brief items of `project_id` and ends wake `wake_id` with `outcome`, in one
/// transaction.
async fn record(
    pool: &SqlitePool,
    wake_id: i64,
    project_id: &str,
    held: &[Finding],
    outcome: Outcome,
    reply_hash: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), SupervisorError> {
    let mut tx = pool.begin_write().await?;
    for finding in held {
        let text: String = finding
            .text
            .chars()
            .take(project_record::MAX_TEXT_CHARS)
            .collect();
        sqlx::query(
            "INSERT INTO supervisor_assistant_brief_items(project_id, kind, text, created_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(finding.tag)
        .bind(text)
        .bind(stamp(now))
        .execute(&mut *tx)
        .await?;
    }
    end_wake(&mut tx, wake_id, outcome, reply_hash, now).await?;
    tx.commit().await?;
    Ok(())
}

/// Sends `urgent` now, as one message, to every secretary brief target. Fails only when no
/// target got it; a target that failed while another got it is logged.
async fn interrupt(
    pool: &SqlitePool,
    wake_id: i64,
    urgent: &[Finding],
    now: DateTime<Utc>,
    home_session: Option<&str>,
) -> Result<(), SupervisorError> {
    let text = urgent
        .iter()
        .map(Finding::line)
        .collect::<Vec<_>>()
        .join("\n\n");
    let job = format!("assistant-{wake_id}");
    let due_at = stamp(now);
    let secretary = crate::secretary::settings(pool).await;
    let mut reached = false;
    let mut failure = None;
    for (job_id, target) in crate::secretary::runner::brief_targets(&job, &secretary, home_session)
    {
        let sent = secretary_deliver::deliver(
            pool,
            &target,
            &Delivery {
                job_id: &job_id,
                due_at: &due_at,
                outcome: "delivered",
                note: None,
                text: &text,
            },
            now,
        )
        .await;
        match sent {
            // `false` is an occurrence claimed before: the owner got it then.
            Ok(_) => reached = true,
            Err(error) => {
                tracing::warn!(%error, %job_id, "an assistant interrupt missed a target");
                failure = Some(error);
            }
        }
    }
    match failure {
        Some(error) if !reached => Err(SupervisorError::Storage(error.to_string())),
        _ => Ok(()),
    }
}

/// The work tools of the assistant conversation: the hub-event tools
/// ([`super::app_work::SUPERVISOR_TOOL_NOT_ALLOWED`] for anything that acts on a session, a submit
/// held for the owner). A request of another scope goes to the fallback handler, and is refused
/// without one.
pub struct AssistantWorkTools {
    tools: AppWorkTools,
    fallback: Option<Arc<dyn WorkToolHandler>>,
}

impl AssistantWorkTools {
    pub fn new(pool: SqlitePool, runtime: Arc<SupervisorRuntime>) -> Self {
        Self {
            tools: AppWorkTools::on(pool, runtime, ASSISTANT_TURNS),
            fallback: None,
        }
    }

    /// Serves the session tools too (of which an assistant turn may only list and read).
    pub fn with_sessions(self, sessions: Arc<SessionTools>) -> Self {
        Self {
            tools: self.tools.with_sessions(sessions),
            ..self
        }
    }

    /// Hands every request of another scope to `fallback`.
    pub fn with_fallback(self, fallback: Arc<dyn WorkToolHandler>) -> Self {
        Self {
            fallback: Some(fallback),
            ..self
        }
    }
}

#[async_trait]
impl WorkToolHandler for AssistantWorkTools {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        match &self.fallback {
            Some(fallback) if request.scope != assistant_scope() => fallback.handle(request).await,
            _ => self.tools.handle(request).await,
        }
    }

    async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        match &self.fallback {
            Some(fallback) if *scope != assistant_scope() => {
                fallback.finish_turn(scope, turn).await;
            }
            _ => self.tools.finish_turn(scope, turn).await,
        }
    }
}

/// The PR lane the digest reads checks and reviews from, when the hub has one.
pub type PrSource = Arc<dyn Fn() -> Option<PrLane> + Send + Sync>;

/// The change-gated project wake loop. [`Self::tick`] wakes at most one project;
/// [`Self::serve`] ticks on every [`nudge`] and every [`FALLBACK_TICK`].
pub struct AssistantLoop {
    pool: SqlitePool,
    supervisor: MhcSupervisor,
    fleet: Arc<dyn FleetSource>,
    prs: PrSource,
    /// The owner home the supervisor's enablement is checked against
    /// ([`settings::is_enabled`]).
    owner_home: Option<String>,
    /// The owner's home chat session, an interrupt's chat target ([`deliver`]).
    home_session: Option<String>,
    busy: tokio::sync::Mutex<()>,
}

impl AssistantLoop {
    pub fn new(
        pool: SqlitePool,
        supervisor: MhcSupervisor,
        fleet: Arc<dyn FleetSource>,
        prs: PrSource,
        owner_home: Option<String>,
        home_session: Option<String>,
    ) -> Self {
        Self {
            pool,
            supervisor,
            fleet,
            prs,
            owner_home,
            home_session,
            busy: tokio::sync::Mutex::new(()),
        }
    }

    /// Ticks on every [`nudge`] and every [`FALLBACK_TICK`], forever.
    pub async fn serve(&self) {
        let mut ticks = tokio::time::interval(FALLBACK_TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticks.tick() => {}
                () = NUDGED.notified() => {}
            }
            if let Err(error) = self.tick(Utc::now()).await {
                tracing::warn!(%error, "the project assistant tick failed");
            }
        }
    }

    /// One look at every project at `now`; returns the id of the wake it ran, if any. Nothing
    /// runs while a wake is in flight, the supervisor is paused or disabled, the assistant is
    /// off or the day's wakes are spent. Otherwise the first project, in name order, that has a
    /// cause to wake (`wake_cause`) is woken; the rest wait for a later tick.
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<Option<i64>, SupervisorError> {
        let Ok(_busy) = self.busy.try_lock() else {
            return Ok(None);
        };
        let storage = |error: crate::error::HubError| SupervisorError::Storage(error.to_string());
        if crate::control::is_paused(&self.pool)
            .await
            .map_err(storage)?
        {
            return Ok(None);
        }
        if !settings::is_enabled(&self.pool, self.owner_home.as_deref())
            .await
            .map_err(storage)?
        {
            return Ok(None);
        }
        let assistant = settings::load(&self.pool).await.map_err(storage)?.assistant;
        if !assistant.enabled
            || wakes_today(&self.pool, now).await? >= i64::from(assistant.max_wakes_per_day)
        {
            return Ok(None);
        }
        let sessions = self.fleet.list().await.map_err(storage)?;
        let prs = (self.prs)();
        let digests = project_digest::build(&self.pool, &sessions, prs.as_ref(), now).await?;
        let recheck = if NudgeClock::default().is_quiet(now) {
            assistant.recheck_quiet_minutes
        } else {
            assistant.recheck_active_minutes
        };
        let recheck = TimeDelta::minutes(i64::from(recheck));
        for digest in digests {
            if let Some((cause, baseline)) = wake_cause(&self.pool, &digest, recheck, now).await? {
                return self.wake(&digest, cause, baseline, now).await.map(Some);
            }
        }
        Ok(None)
    }

    /// Runs one wake of `digest`'s project in the assistant conversation and settles it
    /// ([`Self::settle`]). Any failure once the wake began backs the project off
    /// ([`fail_wake`]); when even that cannot be written, the failure is logged and the wake
    /// stays in flight, which [`wake_cause`] backs off from its start.
    async fn wake(
        &self,
        digest: &ProjectDigest,
        cause: Cause,
        baseline: Option<Wake>,
        now: DateTime<Utc>,
    ) -> Result<i64, SupervisorError> {
        let project = digest.project_id.as_str();
        let record = project_record::render_block(&self.pool, project).await?;
        let changed = changed_lines(
            baseline.as_ref().map(|wake| wake.digest_text.as_str()),
            &digest.text,
        );
        let message = format!(
            "{WAKE_TAG} {}\n## Live (read now)\n{}\n## Changed since last wake\n{changed}\n\
             ## Record\n{record}",
            digest.name, digest.text
        );
        let wake_id =
            begin_wake(&self.pool, project, &digest.hash, &digest.text, cause, now).await?;
        let turn = AppTurnGuard::begin_on(
            &self.supervisor.turns(),
            ASSISTANT_TURNS,
            &format!("wake-{wake_id}"),
            &message,
        );
        let reply = crate::usage::with_cause(
            crate::usage::CallCause::new(WAKE_CAUSE),
            self.supervisor
                .converse_raw(&assistant_scope(), Some(turn.token()), &message),
        )
        .await;
        drop(turn);
        let failure = match reply {
            Ok(raw) => self
                .settle(wake_id, project, baseline.as_ref(), &raw, now)
                .await
                .err()
                .map(|error| error.to_string()),
            Err(fault) => Some(fault.to_string()),
        };
        if let Some(error) = failure {
            tracing::warn!(%error, wake_id, project, "a project wake failed; it backs off");
            if let Err(error) = fail_wake(&self.pool, wake_id, now).await {
                tracing::warn!(
                    %error,
                    wake_id,
                    project,
                    "a failed project wake stayed in flight; it backs off from its start"
                );
            }
        }
        Ok(wake_id)
    }

    /// Settles the in-flight wake `wake_id` of `project` on the engine's `raw` reply: applies
    /// its record directives (a refused set is logged), then delivers its text ([`deliver`]).
    /// A text identical to the `baseline` wake's reply ends the wake silent with nothing
    /// delivered; its directives still apply.
    async fn settle(
        &self,
        wake_id: i64,
        project: &str,
        baseline: Option<&Wake>,
        raw: &str,
        now: DateTime<Utc>,
    ) -> Result<Outcome, SupervisorError> {
        let (text, directives) = project_record::take_directives(raw);
        if let Some(directives) = directives {
            if let Err(error) = project_record::apply(&self.pool, project, &directives, now).await {
                tracing::warn!(%error, wake_id, project, "a wake's record directives were refused");
            }
        }
        let text = text.trim();
        if !text.is_empty() {
            let reply_hash = state_hash(text);
            let repeated =
                baseline.and_then(|wake| wake.reply_hash.as_deref()) == Some(reply_hash.as_str());
            if repeated {
                finish_wake(&self.pool, wake_id, Outcome::Silent, Some(&reply_hash), now).await?;
                return Ok(Outcome::Silent);
            }
        }
        deliver(
            &self.pool,
            wake_id,
            project,
            text,
            now,
            self.home_session.as_deref(),
        )
        .await
    }
}

/// The Projects section of the owner's briefs ([`ProjectBrief`]): one assistant-scope
/// `[PROJECT_BRIEF]` turn over every project with a held brief item or an open blocker or risk
/// ([`brief_message`]). It costs no model call when there is no such project, while the
/// supervisor is paused or disabled or the assistant is off, or when no item is held and the open
/// blockers and risks are those the last delivered brief of the same kind carried
/// ([`standing_hash`]). A turn answered with silence counts as delivered: its held items are
/// marked and its open blockers and risks kept, so the same inputs ask nothing again. A failed
/// turn keeps nothing and is asked again only at a later window: the secretary asks once per
/// window occurrence, at most three a day (the morning brief and two extra windows).
pub struct AssistantBrief {
    pool: SqlitePool,
    supervisor: MhcSupervisor,
    /// The owner home the supervisor's enablement is checked against
    /// ([`settings::is_enabled`]).
    owner_home: Option<String>,
}

impl AssistantBrief {
    pub fn new(pool: SqlitePool, supervisor: MhcSupervisor, owner_home: Option<String>) -> Self {
        Self {
            pool,
            supervisor,
            owner_home,
        }
    }

    /// The section, or `None` when nothing may or needs to be said. The reply comes through
    /// [`MhcSupervisor::converse_in_turn`], so it never carries a record block; an explicit
    /// silence or an empty reply is `None` and kept as delivered ([`ProjectBrief::delivered`]),
    /// a failed turn (logged) is `None` and kept as nothing.
    async fn section(
        &self,
        kind: ProjectBriefKind,
        now: DateTime<Utc>,
    ) -> Result<Option<ProjectSection>, SupervisorError> {
        let storage = |error: crate::error::HubError| SupervisorError::Storage(error.to_string());
        if crate::control::is_paused(&self.pool)
            .await
            .map_err(storage)?
        {
            return Ok(None);
        }
        if !settings::is_enabled(&self.pool, self.owner_home.as_deref())
            .await
            .map_err(storage)?
        {
            return Ok(None);
        }
        if !settings::load(&self.pool)
            .await
            .map_err(storage)?
            .assistant
            .enabled
        {
            return Ok(None);
        }
        // Hashed before the message is read: an entry committed in between is then in the
        // message but not the hash, which costs one extra ask later. The other order would
        // store a hash covering an entry the brief never showed, and skip it as unchanged.
        let standing = standing_hash(&self.pool).await?;
        let Some((message, item_ids)) = brief_message(&self.pool, kind).await? else {
            return Ok(None);
        };
        // Without a held item, a brief whose open blockers and risks are those the last
        // delivered brief of this kind was written from has nothing new: no model call.
        let briefed = secretary_store::state_get(&self.pool, &briefed_key(kind))
            .await
            .map_err(storage)?;
        if item_ids.is_empty() && briefed.as_deref() == Some(standing.as_str()) {
            return Ok(None);
        }
        let turn = AppTurnGuard::begin_on(
            &self.supervisor.turns(),
            ASSISTANT_TURNS,
            &format!("brief-{}", stamp(now)),
            &message,
        );
        let reply = crate::usage::with_cause(
            crate::usage::CallCause::new(BRIEF_CAUSE),
            self.supervisor
                .converse_in_turn(&assistant_scope(), Some(turn.token()), &message),
        )
        .await;
        drop(turn);
        let reply = match reply {
            Ok(reply) => reply,
            Err(fault) => {
                tracing::warn!(%fault, "the project brief turn failed; no Projects section");
                return Ok(None);
            }
        };
        let text = reply.trim();
        let section = ProjectSection {
            text: text.to_owned(),
            item_ids,
            inputs_hash: Some(standing),
        };
        if text.is_empty() || is_explicit_silence(text) {
            // The model saw these inputs and found nothing to say: they are briefed, as a sent
            // section's are, or every later window would ask the same again.
            self.delivered(kind, &section, now).await.map_err(storage)?;
            return Ok(None);
        }
        Ok(Some(section))
    }
}

#[async_trait]
impl ProjectBrief for AssistantBrief {
    async fn projects(&self, kind: ProjectBriefKind, now: DateTime<Utc>) -> Option<ProjectSection> {
        match self.section(kind, now).await {
            Ok(section) => section,
            Err(error) => {
                tracing::warn!(%error, "the Projects section was not written");
                None
            }
        }
    }

    /// Marks the held items `section` carried as delivered and keeps the open blockers and risks
    /// it was written from as the last delivered brief of `kind`'s ([`briefed_key`]).
    async fn delivered(
        &self,
        kind: ProjectBriefKind,
        section: &ProjectSection,
        now: DateTime<Utc>,
    ) -> crate::error::Result<()> {
        if !section.item_ids.is_empty() {
            let mut tx = self.pool.begin_write().await?;
            for id in &section.item_ids {
                sqlx::query(
                    "UPDATE supervisor_assistant_brief_items SET delivered_at = ?
                      WHERE id = ? AND delivered_at IS NULL",
                )
                .bind(stamp(now))
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        }
        if let Some(hash) = section.inputs_hash.as_deref() {
            secretary_store::state_set(&self.pool, &briefed_key(kind), hash, now).await?;
        }
        Ok(())
    }
}

/// `secretary_state` key of the open blockers and risks ([`standing_hash`]) the last delivered
/// Projects section of a brief of `kind` was written from. The morning brief is one kind and the
/// extra windows, whatever their time, another.
fn briefed_key(kind: ProjectBriefKind) -> String {
    let kind = match kind {
        ProjectBriefKind::Morning => "morning",
        ProjectBriefKind::Extra(_) => "extra",
    };
    format!("{BRIEFED_PREFIX}{kind}")
}

/// The hash of every open blocker and risk of every project, by id, kind and text: what a
/// brief keeps saying while nothing changes.
async fn standing_hash(pool: &SqlitePool) -> Result<String, SupervisorError> {
    let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT project_id, id, kind, text FROM supervisor_project_record
          WHERE closed_at IS NULL AND kind IN ('blocker', 'risk')
          ORDER BY project_id, id",
    )
    .fetch_all(pool)
    .await?;
    let lines: Vec<String> = rows
        .into_iter()
        .map(|(project, id, kind, text)| format!("{project} R{id} {kind} {text}"))
        .collect();
    Ok(state_hash(&lines.join("\n")))
}

/// The owner's look at a project's record (`ferryx-cli supervisor assistant record`): the
/// project whose id is `project` or, failing that, whose name is `project` ignoring ASCII case,
/// with its open entries (newest first) and, with `include_closed`, the entries closed in the
/// [`project_record::CLOSED_LIKE_DAYS`] before `now`; those closed as done or declined still keep a
/// matching finding from being raised again. `None` when no project matches; a name two projects
/// share is refused.
pub async fn record_view(
    pool: &SqlitePool,
    project: &str,
    include_closed: bool,
    now: DateTime<Utc>,
) -> Result<Option<Value>, SupervisorError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, name FROM supervisor_projects
          WHERE project_id = ? OR lower(name) = lower(?)
          ORDER BY name, project_id",
    )
    .bind(project)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let (project_id, name) = match rows.iter().find(|(id, _)| id == project) {
        Some(row) => row.clone(),
        None => match rows.as_slice() {
            [] => return Ok(None),
            [row] => row.clone(),
            _ => {
                return Err(SupervisorError::Invalid(format!(
                    "{} projects are named {project:?}; name one by its project id",
                    rows.len()
                )))
            }
        },
    };
    let open: Vec<Value> = project_record::open_entries(pool, &project_id)
        .await?
        .iter()
        .map(entry_view)
        .collect();
    let mut view = serde_json::json!({
        "projectId": project_id,
        "projectName": name,
        "open": open,
    });
    if include_closed {
        let closed: Vec<Value> = project_record::recently_closed(
            pool,
            &project_id,
            project_record::CLOSED_LIKE_DAYS,
            now,
        )
        .await?
        .iter()
        .map(entry_view)
        .collect();
        view["closed"] = Value::Array(closed);
    }
    Ok(Some(view))
}

/// One record entry as [`record_view`] shows it, with its short `R<id>`.
fn entry_view(entry: &project_record::Entry) -> Value {
    serde_json::json!({
        "id": format!("R{}", entry.id),
        "kind": entry.kind.as_str(),
        "source": entry.source.as_str(),
        "text": entry.text,
        "evidence": entry.evidence,
        "observedAt": stamp(entry.observed_at),
        "followUpAt": entry.follow_up_at.map(stamp),
        "closedAt": entry.closed_at.map(stamp),
        "closeReason": entry.close_reason.map(project_record::CloseReason::as_str),
        "supersededBy": entry.superseded_by.map(|id| format!("R{id}")),
    })
}

/// The `[PROJECT_BRIEF]` message of a brief of `kind` and the ids of the held items it carries,
/// or `None` when no project has a held brief item or an open blocker or risk. Per such project,
/// in name order: its open record block, then its held items, oldest first, at most
/// [`MAX_BRIEF_ITEMS`] in all (the rest wait for a later brief).
async fn brief_message(
    pool: &SqlitePool,
    kind: ProjectBriefKind,
) -> Result<Option<(String, Vec<i64>)>, SupervisorError> {
    let projects: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.project_id, p.name FROM supervisor_projects p
          WHERE EXISTS(SELECT 1 FROM supervisor_assistant_brief_items i
                        WHERE i.project_id = p.project_id AND i.delivered_at IS NULL)
             OR EXISTS(SELECT 1 FROM supervisor_project_record r
                        WHERE r.project_id = p.project_id AND r.closed_at IS NULL
                          AND r.kind IN ('blocker', 'risk'))
          ORDER BY p.name, p.project_id",
    )
    .fetch_all(pool)
    .await?;
    if projects.is_empty() {
        return Ok(None);
    }
    let window = match kind {
        ProjectBriefKind::Morning => "morning".to_owned(),
        ProjectBriefKind::Extra(at) => at.format("%H:%M").to_string(),
    };
    let mut message = format!("{BRIEF_TAG}\nWindow: {window} brief");
    let mut item_ids = Vec::new();
    for (project_id, name) in projects {
        let room = MAX_BRIEF_ITEMS - item_ids.len();
        let items: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT id, kind, text FROM supervisor_assistant_brief_items
              WHERE project_id = ? AND delivered_at IS NULL
              ORDER BY id
              LIMIT ?",
        )
        .bind(&project_id)
        .bind(room as i64)
        .fetch_all(pool)
        .await?;
        let record = project_record::render_block(pool, &project_id).await?;
        message.push_str(&format!("\n## {name}\n{record}"));
        if !items.is_empty() {
            message.push_str("\nHeld for this brief:");
        }
        for (id, kind, text) in items {
            message.push_str(&format!("\n- [{kind}] {text}"));
            item_ids.push(id);
        }
    }
    Ok(Some((message, item_ids)))
}

/// Why `digest`'s project should be woken at `now`, with its last settled wake (the baseline
/// the change is measured from), or `None`. A project still backing off from a failed wake is
/// not woken, nor for [`FIRST_RETRY`] from its start one whose newest wake never ended (its
/// failure could not be written, or the hub stopped mid-wake). Otherwise: when it was never
/// woken or its digest hash differs from the baseline's, [`Cause::Recheck`] once `recheck`
/// passed since the baseline started and [`Cause::Change`] before; else [`Cause::FollowUp`]
/// when an open record entry's follow-up came due since then. The digest text alone (a
/// session's time in its state, which the hash leaves out short of its age thresholds) never
/// wakes a project.
async fn wake_cause(
    pool: &SqlitePool,
    digest: &ProjectDigest,
    recheck: TimeDelta,
    now: DateTime<Utc>,
) -> Result<Option<(Cause, Option<Wake>)>, SupervisorError> {
    let project = digest.project_id.as_str();
    let retry_at = last_wake(pool, project)
        .await?
        .and_then(|wake| match wake.finished_at {
            Some(_) => wake.next_retry_at,
            None => Some(wake.started_at + FIRST_RETRY),
        });
    if retry_at.is_some_and(|retry_at| retry_at > now) {
        return Ok(None);
    }
    let Some(baseline) = last_settled_wake(pool, project).await? else {
        return Ok(Some((Cause::Change, None)));
    };
    let cause = if baseline.digest_hash != digest.hash {
        if now - baseline.started_at >= recheck {
            Some(Cause::Recheck)
        } else {
            Some(Cause::Change)
        }
    } else if follow_up_due(pool, project, baseline.started_at, now).await? {
        Some(Cause::FollowUp)
    } else {
        None
    };
    Ok(cause.map(|cause| (cause, Some(baseline))))
}

/// The newest wake of `project_id` that ended without failing.
async fn last_settled_wake(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Option<Wake>, SupervisorError> {
    let row: Option<WakeRow> = sqlx::query_as(
        "SELECT id, project_id, digest_hash, digest_text, cause, started_at, finished_at,
                outcome, reply_hash, next_retry_at
           FROM supervisor_assistant_wakes
          WHERE project_id = ? AND finished_at IS NOT NULL AND outcome <> 'failed'
          ORDER BY id DESC
          LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    row.map(wake_from).transpose()
}

/// Whether an open record entry of `project_id` came due in `(since, now]`.
async fn follow_up_due(
    pool: &SqlitePool,
    project_id: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_project_record
             WHERE project_id = ? AND closed_at IS NULL
               AND follow_up_at > ? AND follow_up_at <= ?)",
    )
    .bind(project_id)
    .bind(stamp(since))
    .bind(stamp(now))
    .fetch_one(pool)
    .await?)
}

/// The lines of `now` not in `before` (`+ `), then those of `before` gone from `now` (`- `),
/// at most [`MAX_CHANGE_CHARS`] characters, cut at a line with "(+N more lines)".
fn changed_lines(before: Option<&str>, now: &str) -> String {
    let Some(before) = before else {
        return "(first wake)".to_owned();
    };
    let old: HashSet<&str> = before.lines().collect();
    let new: HashSet<&str> = now.lines().collect();
    let mut lines: Vec<String> = now
        .lines()
        .filter(|line| !old.contains(line))
        .map(|line| format!("+ {line}"))
        .collect();
    lines.extend(
        before
            .lines()
            .filter(|line| !new.contains(line))
            .map(|line| format!("- {line}")),
    );
    if lines.is_empty() {
        return "(no line changed)".to_owned();
    }
    let mut text = String::new();
    let mut used = 0;
    for (index, line) in lines.iter().enumerate() {
        let more = format!("(+{} more lines)", lines.len() - index);
        let add = line.chars().count() + usize::from(index > 0);
        if used + add + 1 + more.chars().count() > MAX_CHANGE_CHARS {
            if index > 0 {
                text.push('\n');
            }
            text.push_str(&more);
            return text;
        }
        if index > 0 {
            text.push('\n');
        }
        text.push_str(line);
        used += add;
    }
    text
}

/// The wait after a failed wake that follows `earlier_failures` failed wakes in a row:
/// [`FIRST_RETRY`] doubled per earlier failure, at most [`MAX_RETRY`].
pub fn retry_delay(earlier_failures: u32) -> TimeDelta {
    let mut delay = FIRST_RETRY;
    for _ in 0..earlier_failures {
        if delay >= MAX_RETRY {
            break;
        }
        delay = delay * 2;
    }
    delay.min(MAX_RETRY)
}

/// The owner-local day containing `now`, as stored-stamp bounds `[start, end)`.
fn owner_day(now: DateTime<Utc>) -> (String, String) {
    let locale = crate::locale::current();
    let date = locale.local_date(now);
    let next = date.succ_opt().expect("a next day exists");
    (stamp(locale.day_start(date)), stamp(locale.day_start(next)))
}

fn check_hash(what: &str, hash: &str) -> Result<(), SupervisorError> {
    if hash.is_empty() || hash.chars().count() > MAX_HASH_CHARS {
        return Err(SupervisorError::Invalid(format!(
            "a wake {what} is 1 to {MAX_HASH_CHARS} characters"
        )));
    }
    Ok(())
}

/// The project of wake `wake_id`; fails unless the wake exists and has not finished.
async fn require_in_flight(
    conn: &mut SqliteConnection,
    wake_id: i64,
) -> Result<String, SupervisorError> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT project_id, finished_at FROM supervisor_assistant_wakes WHERE id = ?",
    )
    .bind(wake_id)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        None => Err(SupervisorError::NotFound {
            kind: "assistant wake",
            id: wake_id.to_string(),
        }),
        Some((_, Some(_))) => Err(SupervisorError::Invalid(format!(
            "wake {wake_id} has already finished"
        ))),
        Some((project_id, None)) => Ok(project_id),
    }
}

type WakeRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn wake_from(row: WakeRow) -> Result<Wake, SupervisorError> {
    let (
        id,
        project_id,
        digest_hash,
        digest_text,
        cause,
        started_at,
        finished_at,
        outcome,
        reply_hash,
        next_retry_at,
    ) = row;
    Ok(Wake {
        id,
        project_id,
        digest_hash,
        digest_text,
        cause: Cause::parse(&cause)?,
        started_at: parse_stamp(id, &started_at)?,
        finished_at: finished_at.map(|at| parse_stamp(id, &at)).transpose()?,
        outcome: outcome.as_deref().map(Outcome::parse).transpose()?,
        reply_hash,
        next_retry_at: next_retry_at.map(|at| parse_stamp(id, &at)).transpose()?,
    })
}

/// One fixed timestamp form, so stored times order and compare as text.
fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_stamp(id: i64, value: &str) -> Result<DateTime<Utc>, SupervisorError> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| SupervisorError::Invalid(format!("wake {id} time {value:?}: {error}")))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::locale::OwnerLocale;
    use crate::supervisor::app_work::APP_TURNS;
    use crate::supervisor::{create_project, ensure_identity};

    async fn fixture() -> (SqlitePool, String, String) {
        let pool = crate::storage::memory().await.unwrap();
        let sid = ensure_identity(&pool, "desktop:owner")
            .await
            .unwrap()
            .supervisor_id;
        let project = create_project(&pool, &sid, "x", "github.com/example/x")
            .await
            .unwrap();
        (pool, sid, project.project_id)
    }

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, 0).unwrap()
    }

    async fn begin(pool: &SqlitePool, project: &str, now: DateTime<Utc>) -> i64 {
        begin_wake(pool, project, "h1", "digest", Cause::Change, now)
            .await
            .unwrap()
    }

    #[test]
    fn only_owner_conversations_are_owner_scopes() {
        const { assert!(!ASSISTANT_TURNS.owner_authored) };
        assert_eq!(assistant_scope().channel_key, ASSISTANT_CHANNEL);
        assert_eq!(assistant_scope().project_id, None);
        assert_ne!(assistant_scope().key(), system_scope().key());
        assert!(!is_owner_scope(&assistant_scope()));
        assert!(!is_owner_scope(&system_scope()));
        assert!(is_owner_scope(&APP_TURNS.scope()));
        assert!(is_owner_scope(&ConversationScope {
            project_id: Some("p".into()),
            channel_key: ASSISTANT_CHANNEL.into(),
        }));
    }

    #[tokio::test]
    async fn the_day_rolls_over_in_the_owner_time_zone() {
        let (pool, _, project) = fixture().await;
        // Seoul (the test default): 14:30Z is 23:30 on the 15th, 15:10Z is 00:10 on the 16th.
        let late = begin(&pool, &project, at(14, 30)).await;
        finish_wake(&pool, late, Outcome::Interrupt, Some("r1"), at(14, 40))
            .await
            .unwrap();
        assert_eq!(wakes_today(&pool, at(14, 59)).await.unwrap(), 1);
        assert_eq!(interrupts_today(&pool, at(14, 59)).await.unwrap(), 1);
        assert_eq!(wakes_today(&pool, at(15, 0)).await.unwrap(), 0);
        assert_eq!(interrupts_today(&pool, at(15, 0)).await.unwrap(), 0);
        let early = begin(&pool, &project, at(15, 10)).await;
        finish_wake(&pool, early, Outcome::Brief, None, at(15, 20))
            .await
            .unwrap();
        assert_eq!(wakes_today(&pool, at(15, 30)).await.unwrap(), 1);
        assert_eq!(
            interrupts_today(&pool, at(15, 30)).await.unwrap(),
            0,
            "a brief is not an interrupt"
        );
        crate::locale::scope(OwnerLocale::english_utc(), async {
            assert_eq!(wakes_today(&pool, at(15, 30)).await.unwrap(), 2);
            assert_eq!(interrupts_today(&pool, at(15, 30)).await.unwrap(), 1);
            let next_day = Utc.with_ymd_and_hms(2026, 12, 16, 0, 0, 0).unwrap();
            assert_eq!(wakes_today(&pool, next_day).await.unwrap(), 0);
        })
        .await;
        let last = last_wake(&pool, &project).await.unwrap().expect("a wake");
        assert_eq!(last.id, early);
        assert_eq!(last.outcome, Some(Outcome::Brief));
        assert_eq!(last.finished_at, Some(at(15, 20)));
        assert_eq!(last.started_at, at(15, 10));
        assert_eq!(last.cause, Cause::Change);
        assert_eq!(last.reply_hash, None);
    }

    #[tokio::test]
    async fn failed_wakes_back_off_by_doubling() {
        let (pool, sid, project) = fixture().await;
        let mut now = at(1, 0);
        for minutes in [5, 10, 20, 40, 80, 160, 240, 240, 240] {
            let wake = begin(&pool, &project, now).await;
            let retry_at = fail_wake(&pool, wake, now).await.unwrap();
            assert_eq!(retry_at - now, TimeDelta::minutes(minutes));
            let last = last_wake(&pool, &project).await.unwrap().unwrap();
            assert_eq!(last.outcome, Some(Outcome::Failed));
            assert_eq!(last.next_retry_at, Some(retry_at));
            now = retry_at;
        }
        let ok = begin(&pool, &project, now).await;
        finish_wake(&pool, ok, Outcome::Silent, Some("r1"), now)
            .await
            .unwrap();
        let wake = begin(&pool, &project, now).await;
        assert_eq!(
            fail_wake(&pool, wake, now).await.unwrap() - now,
            FIRST_RETRY,
            "a finished wake ends the streak"
        );
        let other = create_project(&pool, &sid, "y", "github.com/example/y")
            .await
            .unwrap()
            .project_id;
        let first = begin(&pool, &other, now).await;
        assert_eq!(
            fail_wake(&pool, first, now).await.unwrap() - now,
            FIRST_RETRY,
            "each project backs off on its own"
        );
        assert_eq!(retry_delay(0), FIRST_RETRY);
        assert_eq!(retry_delay(u32::MAX), MAX_RETRY);
    }

    async fn transcript(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn brief_items(pool: &SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT kind, text FROM supervisor_assistant_brief_items ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// One wake of `project` at `now` whose reply is `reply`, delivered without a home session.
    async fn wake_with(
        pool: &SqlitePool,
        project: &str,
        reply: &str,
        now: DateTime<Utc>,
    ) -> Outcome {
        let wake = begin(pool, project, now).await;
        deliver(pool, wake, project, reply, now, None)
            .await
            .unwrap()
    }

    #[test]
    fn a_reply_splits_into_tagged_findings() {
        let reply = "Looked at x.\n[Blocker] session:mac/s1 waits for input\n  since 10:00\n\n- [risk] disk\n[fyi] joins the risk\n[opportunity]\n[dependency] needs pr:Ex/X#0012.\n**[blocker]** bold tag\n__[risk]__ underlined tag";
        let found: Vec<(&str, String)> = findings(reply)
            .into_iter()
            .map(|finding| (finding.tag, finding.text))
            .collect();
        assert_eq!(
            found,
            [
                ("note", "Looked at x.".to_owned()),
                (
                    "blocker",
                    "session:mac/s1 waits for input\n  since 10:00".to_owned()
                ),
                ("risk", "disk\n[fyi] joins the risk".to_owned()),
                ("dependency", "needs pr:Ex/X#0012.".to_owned()),
                ("blocker", "bold tag".to_owned()),
                ("risk", "underlined tag".to_owned()),
            ]
        );
        assert_eq!(evidence_in("needs pr:Ex/X#0012."), ["pr:ex/x#12"]);
        assert_eq!(evidence_in("(session:Mac/s1)"), ["session:mac/s1"]);
        assert_eq!(
            evidence_in("session:mac/s9, then pr:example/x#12 and pr:Example/X#12"),
            ["session:mac/s9", "pr:example/x#12"]
        );
        assert!(evidence_in("on branch:x/main only").is_empty());
        assert_eq!(
            evidence_in("session:mac/s1: waiting for input"),
            ["session:mac/s1"],
            "a ref ending its clause with a colon"
        );
        assert!(findings("  \n").is_empty());
    }

    #[tokio::test]
    async fn a_blocker_interrupts_and_an_opportunity_waits_for_the_brief() {
        let (pool, _, project) = fixture().await;
        let now = at(3, 0);
        let reply = "[blocker] session:mac/s1 is waiting for input\nsince 11:40\n[opportunity] PR 7 could merge";
        assert_eq!(
            wake_with(&pool, &project, reply, now).await,
            Outcome::Interrupt
        );
        let rows = transcript(&pool).await;
        assert_eq!(
            rows,
            ["[blocker] session:mac/s1 is waiting for input\nsince 11:40"]
        );
        eprintln!("QA app transcript row: {:?}", rows[0]);
        assert_eq!(
            brief_items(&pool).await,
            [("opportunity".to_owned(), "PR 7 could merge".to_owned())]
        );
        let last = last_wake(&pool, &project).await.unwrap().unwrap();
        assert_eq!(last.outcome, Some(Outcome::Interrupt));
        assert_eq!(last.finished_at, Some(now));
        assert_eq!(last.reply_hash, Some(state_hash(reply)));
        assert_eq!(interrupts_today(&pool, now).await.unwrap(), 1);
    }

    /// Sets the brief target to both the app and the home chat, and returns a home session key.
    async fn app_and_home(pool: &SqlitePool) -> String {
        crate::secretary::save_settings(
            pool,
            &crate::secretary::Settings {
                brief_target: crate::secretary::BriefTarget::Both,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        crate::supervisor::goal_report::session_of(
            ChannelProvider::Slack,
            "C1",
            "111.222",
            "slack:T1:U-owner",
        )
        .storage_key()
    }

    async fn queued(pool: &SqlitePool, home: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ?")
            .bind(home)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_english_blocker_reaches_a_korean_owners_app_and_home_chat() {
        let (pool, _, project) = fixture().await;
        let home = app_and_home(&pool).await;
        let now = at(3, 0);
        // English model text is foreign prose to a Korean owner; only reply_to_owner lets it out.
        let reply = "[blocker] session:mac/s1 is waiting for input";
        let outcome = crate::locale::scope(OwnerLocale::korean(), async {
            let wake = begin(&pool, &project, now).await;
            deliver(&pool, wake, &project, reply, now, Some(&home))
                .await
                .unwrap()
        })
        .await;
        assert_eq!(outcome, Outcome::Interrupt);
        assert_eq!(transcript(&pool).await, [reply]);
        assert_eq!(
            queued(&pool, &home).await,
            [reply],
            "the owner's reply is never dropped as foreign prose"
        );
        let claims: Vec<String> =
            sqlx::query_scalar("SELECT job_id FROM secretary_occurrences ORDER BY job_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(claims.len(), 2);
        assert!(claims.iter().all(|job| job.starts_with("assistant-")));
        assert!(brief_items(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_korean_blocker_reaches_the_app_and_the_home_chat() {
        let (pool, _, project) = fixture().await;
        let home = app_and_home(&pool).await;
        let now = at(3, 0);
        let reply = "[blocker] ferryx 세션이 입력을 기다리고 있어요.";
        let outcome = crate::locale::scope(OwnerLocale::korean(), async {
            let wake = begin(&pool, &project, now).await;
            deliver(&pool, wake, &project, reply, now, Some(&home))
                .await
                .unwrap()
        })
        .await;
        assert_eq!(outcome, Outcome::Interrupt);
        assert_eq!(transcript(&pool).await, [reply]);
        assert_eq!(queued(&pool, &home).await, [reply]);
        assert!(brief_items(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_fifth_interrupt_waits_for_the_brief() {
        let (pool, _, project) = fixture().await;
        for minute in 0..4 {
            let reply = format!("[risk] risk number {minute}");
            let outcome = wake_with(&pool, &project, &reply, at(3, minute)).await;
            assert_eq!(outcome, Outcome::Interrupt);
        }
        let fifth = wake_with(&pool, &project, "[blocker] one more", at(3, 10)).await;
        assert_eq!(fifth, Outcome::Brief);
        assert_eq!(transcript(&pool).await.len(), 4);
        assert_eq!(
            brief_items(&pool).await,
            [("blocker".to_owned(), "one more".to_owned())]
        );
        assert_eq!(interrupts_today(&pool, at(3, 10)).await.unwrap(), 4);
    }

    #[tokio::test]
    async fn a_quiet_hours_blocker_waits_for_the_brief() {
        let (pool, _, project) = fixture().await;
        // 16:00Z is 01:00 in Seoul, inside the default quiet hours.
        let outcome = wake_with(&pool, &project, "[blocker] build is red", at(16, 0)).await;
        assert_eq!(outcome, Outcome::Brief);
        assert!(transcript(&pool).await.is_empty());
        assert_eq!(
            brief_items(&pool).await,
            [("blocker".to_owned(), "build is red".to_owned())]
        );
    }

    #[tokio::test]
    async fn a_closed_finding_is_never_sent_again() {
        let (pool, _, project) = fixture().await;
        let refs = vec!["pr:example/x#12".to_owned()];
        let id = project_record::add(
            &pool,
            &project_record::NewEntry {
                project_id: &project,
                kind: "blocker",
                text: "PR 12 fails CI.",
                source: "observed",
                evidence: &refs,
                follow_up_at: None,
            },
            project_record::Origin::Hub,
            at(1, 0),
        )
        .await
        .unwrap();
        project_record::close(
            &pool,
            &project,
            id,
            project_record::CloseReason::Declined,
            at(2, 0),
        )
        .await
        .unwrap();
        let reply = "[blocker] Checks on pr:Example/X#12 still fail.";
        let outcome = wake_with(&pool, &project, reply, at(3, 0)).await;
        assert_eq!(outcome, Outcome::Silent);
        // The declined blocker's evidence silences any kind of finding, wherever the ref sits.
        let reworded = [
            "[risk] pr:example/x#12 may slip the release",
            "[opportunity] after session:mac/s9 ends, retry pr:example/x#12",
        ];
        for (minute, reply) in reworded.into_iter().enumerate() {
            let outcome = wake_with(&pool, &project, reply, at(3, 1 + minute as u32)).await;
            assert_eq!(outcome, Outcome::Silent, "{reply:?}");
        }
        assert!(transcript(&pool).await.is_empty());
        assert!(brief_items(&pool).await.is_empty());
    }

    /// Adds an open `kind` entry of `project` citing `evidence` at 01:00 and returns its id.
    async fn add_entry(pool: &SqlitePool, project: &str, kind: &str, evidence: &str) -> i64 {
        let refs = vec![evidence.to_owned()];
        project_record::add(
            pool,
            &project_record::NewEntry {
                project_id: project,
                kind,
                text: &format!("{kind} on {evidence}"),
                source: "observed",
                evidence: &refs,
                follow_up_at: None,
            },
            project_record::Origin::Hub,
            at(1, 0),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_owner_record_view_shows_closed_entries_only_on_request() {
        let (pool, sid, project) = fixture().await;
        let open = add_entry(&pool, &project, "risk", "session:mac/s1").await;
        let done = add_entry(&pool, &project, "blocker", "session:mac/s2").await;
        project_record::close(
            &pool,
            &project,
            done,
            project_record::CloseReason::Done,
            at(2, 0),
        )
        .await
        .unwrap();

        // By name, ignoring case: the open entry only.
        let view = record_view(&pool, "X", false, at(3, 0))
            .await
            .unwrap()
            .expect("the project is found by its name");
        assert_eq!(view["projectId"], project.as_str());
        let ids = |list: &Value| -> Vec<String> {
            list.as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(ids(&view["open"]), [format!("R{open}")]);
        assert!(view.get("closed").is_none());

        // By id with closed entries: the done blocker, with its reason.
        let all = record_view(&pool, &project, true, at(3, 0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ids(&all["closed"]), [format!("R{done}")]);
        assert_eq!(all["closed"][0]["closeReason"], "done");
        let later = record_view(
            &pool,
            &project,
            true,
            at(3, 0) + TimeDelta::days(project_record::CLOSED_LIKE_DAYS + 1),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(ids(&later["closed"]).is_empty(), "closed beyond the window");

        assert!(record_view(&pool, "nope", true, at(3, 0))
            .await
            .unwrap()
            .is_none());
        create_project(&pool, &sid, "X", "github.com/example/x2")
            .await
            .unwrap();
        assert!(matches!(
            record_view(&pool, "x", false, at(3, 0)).await,
            Err(SupervisorError::Invalid(_))
        ));
        assert!(
            record_view(&pool, &project, false, at(3, 0))
                .await
                .unwrap()
                .is_some(),
            "an id still names one project"
        );
    }

    #[tokio::test]
    async fn a_finished_entry_silences_only_its_own_kind() {
        let (pool, _, project) = fixture().await;
        // The supervisor's own record directive supersedes a note on session:mac/s1.
        let note = add_entry(&pool, &project, "note", "session:mac/s1").await;
        let block = format!(
            "{}\n{{\"close\":[{{\"id\":\"R{note}\",\"reason\":\"superseded\"}}]}}\n```",
            project_record::RECORD_FENCE
        );
        let (_, directives) = project_record::take_directives(&block);
        project_record::apply(&pool, &project, &directives.unwrap(), at(2, 0))
            .await
            .unwrap();
        let reply = "[blocker] session:mac/s1 is waiting for input";
        assert_eq!(
            wake_with(&pool, &project, reply, at(3, 0)).await,
            Outcome::Interrupt,
            "a superseded note does not silence a new blocker on its session"
        );
        assert_eq!(transcript(&pool).await, [reply]);

        // A blocker finished as done silences a blocker on its ref, not a risk.
        let blocker = add_entry(&pool, &project, "blocker", "session:mac/s2").await;
        project_record::close(
            &pool,
            &project,
            blocker,
            project_record::CloseReason::Done,
            at(2, 0),
        )
        .await
        .unwrap();
        let done = "[blocker] session:mac/s2: no input yet";
        let outcome = wake_with(&pool, &project, done, at(3, 1)).await;
        assert_eq!(outcome, Outcome::Silent);
        let risk = "[risk] session:mac/s2 may lose its work";
        let outcome = wake_with(&pool, &project, risk, at(3, 2)).await;
        assert_eq!(outcome, Outcome::Interrupt);
        assert_eq!(transcript(&pool).await, [reply, risk]);
    }

    #[tokio::test]
    async fn a_sent_interrupt_never_fails_its_wake() {
        let (pool, _, project) = fixture().await;
        // The send goes out, but the wake can then end in no way other than failed.
        sqlx::query(
            "CREATE TRIGGER test_refuse_interrupt_end BEFORE UPDATE ON supervisor_assistant_wakes
             WHEN NEW.outcome <> 'failed'
             BEGIN SELECT RAISE(ABORT, 'the wake cannot end'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let now = at(3, 0);
        let wake = begin(&pool, &project, now).await;
        let reply = "[blocker] session:mac/s1 is waiting for input";
        let outcome = deliver(&pool, wake, &project, reply, now, None).await;
        assert_eq!(outcome.unwrap(), Outcome::Interrupt);
        assert_eq!(transcript(&pool).await, [reply]);
        let last = last_wake(&pool, &project).await.unwrap().unwrap();
        assert_eq!(
            (last.id, last.finished_at, last.outcome),
            (wake, None, None),
            "the wake stays in flight, never failed"
        );

        // Once the write works again, a sent interrupt ends its wake as an interrupt.
        sqlx::query("DROP TRIGGER test_refuse_interrupt_end")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER test_refuse_brief_item BEFORE INSERT ON supervisor_assistant_brief_items
             BEGIN SELECT RAISE(ABORT, 'the brief item cannot be written'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let later = at(3, 5);
        let wake = begin(&pool, &project, later).await;
        let reply = "[risk] disk is nearly full\n[opportunity] PR 7 could merge";
        let outcome = deliver(&pool, wake, &project, reply, later, None).await;
        assert_eq!(outcome.unwrap(), Outcome::Interrupt);
        let last = last_wake(&pool, &project).await.unwrap().unwrap();
        assert_eq!((last.id, last.outcome), (wake, Some(Outcome::Interrupt)));
        assert_eq!(interrupts_today(&pool, later).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_sent_interrupt_counts_even_when_a_later_step_fails() {
        let (pool, _, project) = fixture().await;
        let home = app_and_home(&pool).await;
        for refuse in [
            "CREATE TRIGGER test_refuse_app_line BEFORE INSERT ON supervisor_app_transcript
             BEGIN SELECT RAISE(ABORT, 'the app line cannot be written'); END",
            "CREATE TRIGGER test_refuse_brief_item BEFORE INSERT ON supervisor_assistant_brief_items
             BEGIN SELECT RAISE(ABORT, 'the brief item cannot be written'); END",
        ] {
            sqlx::query(refuse).execute(&pool).await.unwrap();
        }
        let now = at(3, 0);
        let wake = begin(&pool, &project, now).await;
        let reply = "[blocker] session:mac/s1 is waiting for input\n[opportunity] PR 7 could merge";
        let outcome = deliver(&pool, wake, &project, reply, now, Some(&home))
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Interrupt);
        assert_eq!(
            queued(&pool, &home).await,
            ["[blocker] session:mac/s1 is waiting for input"]
        );
        let last = last_wake(&pool, &project).await.unwrap().unwrap();
        assert_eq!(last.outcome, Some(Outcome::Interrupt));
        assert_eq!(last.finished_at, Some(now));
        assert_eq!(interrupts_today(&pool, now).await.unwrap(), 1);

        // A send no target got leaves the wake in flight for the caller to fail.
        let later = at(3, 5);
        let wake = begin(&pool, &project, later).await;
        assert!(deliver(&pool, wake, &project, "[blocker] x", later, None)
            .await
            .is_err());
        let last = last_wake(&pool, &project).await.unwrap().unwrap();
        assert_eq!((last.id, last.outcome), (wake, None));
        assert_eq!(interrupts_today(&pool, later).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn no_reply_sends_nothing() {
        let (pool, _, project) = fixture().await;
        for (minute, reply) in ["NO_REPLY", "  [SILENT] ", ""].into_iter().enumerate() {
            let outcome = wake_with(&pool, &project, reply, at(3, minute as u32)).await;
            assert_eq!(outcome, Outcome::Silent, "{reply:?}");
        }
        assert!(transcript(&pool).await.is_empty());
        assert!(brief_items(&pool).await.is_empty());
        assert_eq!(interrupts_today(&pool, at(4, 0)).await.unwrap(), 0);
        let last = last_wake(&pool, &project).await.unwrap().unwrap();
        assert_eq!(last.reply_hash, None);
        let wake = begin(&pool, &project, at(4, 0)).await;
        assert!(matches!(
            deliver(&pool, wake, "other", "x", at(4, 0), None).await,
            Err(SupervisorError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn a_wake_ends_once_and_invalid_input_writes_nothing() {
        let (pool, _, project) = fixture().await;
        let now = at(3, 0);
        let wake = begin(&pool, &project, now).await;
        assert!(matches!(
            finish_wake(&pool, wake, Outcome::Failed, None, now).await,
            Err(SupervisorError::Invalid(_))
        ));
        finish_wake(&pool, wake, Outcome::Silent, None, now)
            .await
            .unwrap();
        assert!(matches!(
            finish_wake(&pool, wake, Outcome::Interrupt, None, now).await,
            Err(SupervisorError::Invalid(_))
        ));
        assert!(matches!(
            fail_wake(&pool, wake, now).await,
            Err(SupervisorError::Invalid(_))
        ));
        assert!(matches!(
            fail_wake(&pool, wake + 100, now).await,
            Err(SupervisorError::NotFound { .. })
        ));
        assert!(matches!(
            begin_wake(&pool, "no-such-project", "h", "d", Cause::Recheck, now).await,
            Err(SupervisorError::NotFound { .. })
        ));
        let long = "x".repeat(MAX_DIGEST_CHARS + 1);
        assert!(matches!(
            begin_wake(&pool, &project, "h", &long, Cause::FollowUp, now).await,
            Err(SupervisorError::Invalid(_))
        ));
        assert!(matches!(
            begin_wake(&pool, &project, "", "d", Cause::FollowUp, now).await,
            Err(SupervisorError::Invalid(_))
        ));
        assert_eq!(wakes_today(&pool, now).await.unwrap(), 1);
        assert_eq!(last_wake(&pool, "no-such-project").await.unwrap(), None);
        assert_eq!(Cause::parse("follow_up").unwrap(), Cause::FollowUp);
        assert!(Outcome::parse("loud").is_err());
    }
}

/// The change-gated wake loop (todo 6) on the scripted engine, with injected time.
#[cfg(test)]
mod loop_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use chrono::TimeZone;
    use serde_json::json;

    use super::*;
    use crate::error::HubError;
    use crate::locale::OwnerLocale;
    use crate::meta::mhc_supervisor::tests::{all_capabilities, Harness};
    use crate::meta::mhc_supervisor::WorkToolCall;
    use crate::supervisor::app_work::SUPERVISOR_TOOL_NOT_ALLOWED;
    use crate::supervisor::panel_contract::{FleetSession, SessionRef};
    use crate::supervisor::system_work::tests::owner_pool;

    const HOME: &str = "/home/owner/.omo";

    #[derive(Default)]
    struct Fleet(Mutex<Vec<FleetSession>>);

    impl Fleet {
        fn set(&self, sessions: Vec<FleetSession>) {
            *self.0.lock().unwrap() = sessions;
        }
    }

    #[async_trait]
    impl FleetSource for Fleet {
        async fn list(&self) -> Result<Vec<FleetSession>, HubError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, 0).unwrap()
    }

    /// The one session in `owner_pool`'s ferryx checkout on host-a, in `state` since `since`.
    fn session(state: &str, title: &str, since: Option<DateTime<Utc>>) -> FleetSession {
        serde_json::from_value(json!({
            "sessionRef": "host-a:s1",
            "hostId": "host-a",
            "hostLabel": "host-a",
            "title": title,
            "cwd": "/home/owner/code/ferryx",
            "agent": "claude",
            "state": state,
            "stateSource": "provider",
            "stateSinceMs": since.map(|at| at.timestamp_millis()),
            "screenChangedAtMs": null,
            "pendingPrompt": null,
            "lastAssistantLine": null,
            "updatedAtMs": 0,
            "stale": false,
            "branch": "main",
        }))
        .unwrap()
    }

    /// A state entered five hours before `at`: past every digest age threshold by then, so the
    /// session's ageing alone changes no hash.
    fn past_every_threshold(at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        Some(at - TimeDelta::hours(5))
    }

    struct Rig {
        pool: SqlitePool,
        project: String,
        harness: Harness,
        fleet: Arc<Fleet>,
        assistant: AssistantLoop,
    }

    /// An enabled supervisor with the ferryx project, one working session and a scripted engine
    /// whose assistant-scope tool calls reach [`AssistantWorkTools`].
    async fn rig(tag: &str) -> Rig {
        let pool = owner_pool().await;
        settings::set_enabled(&pool, true, HOME).await.unwrap();
        let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_projects")
            .fetch_one(&pool)
            .await
            .unwrap();
        let harness = Harness::new(tag, all_capabilities());
        let supervisor = harness.supervisor();
        let runtime = SupervisorRuntime::of_test_thread();
        supervisor.set_work_handler(
            Arc::new(AssistantWorkTools::new(pool.clone(), Arc::clone(&runtime))),
            runtime,
        );
        let fleet = Arc::new(Fleet::default());
        fleet.set(vec![session("working", "task", None)]);
        let assistant = AssistantLoop::new(
            pool.clone(),
            supervisor,
            fleet.clone(),
            Arc::new(|| None::<PrLane>),
            Some(HOME.to_owned()),
            None,
        );
        Rig {
            pool,
            project,
            harness,
            fleet,
            assistant,
        }
    }

    /// The prompts the engine received; every conversation it opened is the assistant's.
    fn wake_prompts(harness: &Harness) -> Vec<String> {
        let scope = json!(assistant_scope().key());
        let opens = harness.peer.of_type("open_session");
        assert!(
            opens
                .iter()
                .all(|open| open["context"]["ferryx_scope"] == scope),
            "{opens:?}"
        );
        harness
            .peer
            .of_type("prompt")
            .into_iter()
            .filter_map(|prompt| prompt["message"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn a_changed_project_wakes_the_supervisor_once() {
        let rig = rig("assistant-change").await;
        let first = rig.assistant.tick(at(1, 0)).await.unwrap();
        assert!(first.is_some(), "a project never woken is woken once");
        for minute in 1..=5 {
            assert_eq!(rig.assistant.tick(at(1, minute)).await.unwrap(), None);
        }
        assert_eq!(wake_prompts(&rig.harness).len(), 1);

        rig.fleet.set(vec![session("waiting", "task", None)]);
        let woken = rig
            .assistant
            .tick(at(1, 10))
            .await
            .unwrap()
            .expect("a wake");
        for minute in 11..=20 {
            assert_eq!(rig.assistant.tick(at(1, minute)).await.unwrap(), None);
        }
        let prompts = wake_prompts(&rig.harness);
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert!(
            !rig.harness.peer.of_type("open_session").is_empty(),
            "the wake opened the assistant conversation"
        );
        let wake = &prompts[1];
        eprintln!("QA wake prompt:\n{wake}");
        assert!(
            wake.starts_with("[PROJECT_WAKE] ferryx\n## Live (read now)\nProject ferryx ("),
            "{wake}"
        );
        assert!(wake.contains("## Changed since last wake\n+ "), "{wake}");
        assert!(wake.contains("| waiting |"), "{wake}");
        assert!(
            wake.contains(&format!("## Record\n{}", project_record::BLOCK_HEADER)),
            "{wake}"
        );
        assert!(prompts[0].contains("## Changed since last wake\n(first wake)\n"));
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!((last.id, last.cause), (woken, Cause::Change));
        assert!(last.finished_at.is_some());
        assert_ne!(last.outcome, Some(Outcome::Failed));
    }

    #[tokio::test]
    async fn an_unchanged_fleet_costs_no_model_call() {
        let rig = rig("assistant-unchanged").await;
        // Seoul: 01:00Z to 09:20Z is 10:00 to 18:20, active hours with a 60-minute recheck. The
        // session is already past the last age threshold, so only its shown time moves.
        let working = vec![session("working", "task", past_every_threshold(at(1, 0)))];
        rig.fleet.set(working.clone());
        rig.assistant
            .tick(at(1, 0))
            .await
            .unwrap()
            .expect("the first look wakes once");
        let last = at(1, 0) + TimeDelta::minutes(500);
        for tick in 1..=50 {
            let now = at(1, 0) + TimeDelta::minutes(10 * tick);
            assert_eq!(rig.assistant.tick(now).await.unwrap(), None, "{now}");
        }
        assert_eq!(
            wake_prompts(&rig.harness).len(),
            1,
            "50 ticks over eight hours of a session only ageing in its state cost no prompt"
        );
        assert_eq!(wakes_today(&rig.pool, last).await.unwrap(), 1);
        // The digest text did move with the clock; only its hash stayed.
        let baseline = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        let digests = project_digest::build(&rig.pool, &working, None, last)
            .await
            .unwrap();
        let now = digests
            .iter()
            .find(|digest| digest.project_id == rig.project)
            .unwrap();
        assert_ne!(now.text, baseline.digest_text);
        assert_eq!(now.hash, baseline.digest_hash);
    }

    #[tokio::test]
    async fn a_paused_supervisor_never_wakes_for_projects() {
        let rig = rig("assistant-paused").await;
        crate::control::set_paused(&rig.pool, true).await.unwrap();
        for minute in 0..5 {
            let state = if minute % 2 == 0 {
                "blocked"
            } else {
                "working"
            };
            rig.fleet.set(vec![session(state, "task", None)]);
            assert_eq!(rig.assistant.tick(at(1, minute)).await.unwrap(), None);
        }
        crate::control::set_paused(&rig.pool, false).await.unwrap();
        // The assistant's own switch, and the supervisor's, stop it as well.
        settings::set_assistant(
            &rig.pool,
            settings::AssistantSettings {
                enabled: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rig.assistant.tick(at(1, 10)).await.unwrap(), None);
        settings::set_assistant(&rig.pool, settings::AssistantSettings::default())
            .await
            .unwrap();
        settings::set_enabled(&rig.pool, false, HOME).await.unwrap();
        assert_eq!(rig.assistant.tick(at(1, 11)).await.unwrap(), None);
        assert!(wake_prompts(&rig.harness).is_empty());
        assert_eq!(wakes_today(&rig.pool, at(1, 11)).await.unwrap(), 0);

        settings::set_enabled(&rig.pool, true, HOME).await.unwrap();
        assert!(rig.assistant.tick(at(1, 12)).await.unwrap().is_some());
        assert_eq!(wake_prompts(&rig.harness).len(), 1);
    }

    #[tokio::test]
    async fn twenty_five_changing_ticks_wake_twenty_four_times_a_day() {
        let rig = rig("assistant-cap").await;
        for tick in 0..25u32 {
            let state = if tick % 2 == 0 { "blocked" } else { "working" };
            rig.fleet.set(vec![session(state, "task", None)]);
            rig.assistant.tick(at(1, tick)).await.unwrap();
        }
        assert_eq!(wake_prompts(&rig.harness).len(), 24);
        assert_eq!(wakes_today(&rig.pool, at(1, 24)).await.unwrap(), 24);
        // 15:30Z is the next owner-local (Seoul) day: the cap starts afresh.
        crate::locale::scope(OwnerLocale::korean(), async {
            rig.fleet.set(vec![session("idle", "task", None)]);
            assert!(rig.assistant.tick(at(15, 30)).await.unwrap().is_some());
        })
        .await;
        assert_eq!(wake_prompts(&rig.harness).len(), 25);
    }

    /// Ticks `rig` every 10 minutes after `from` up to `until`, excluded, asserting no wake.
    async fn idle_ticks(rig: &Rig, from: DateTime<Utc>, until: DateTime<Utc>) {
        let mut now = from + TimeDelta::minutes(10);
        while now < until {
            assert_eq!(rig.assistant.tick(now).await.unwrap(), None, "{now}");
            now += TimeDelta::minutes(10);
        }
    }

    async fn last_cause(rig: &Rig) -> Cause {
        last_wake(&rig.pool, &rig.project)
            .await
            .unwrap()
            .unwrap()
            .cause
    }

    #[tokio::test]
    async fn the_recheck_waits_four_hours_in_quiet_hours_and_one_hour_otherwise() {
        crate::locale::scope(OwnerLocale::korean(), async {
            // Seoul quiet hours are 15:00Z to 22:59Z (00:00 to 07:59 local).
            let quiet = rig("assistant-recheck-quiet").await;
            let since = past_every_threshold(at(15, 0));
            quiet.fleet.set(vec![session("working", "task", since)]);
            quiet
                .assistant
                .tick(at(15, 0))
                .await
                .unwrap()
                .expect("a first wake");
            // Hours of a session ageing in its state past the last age threshold wake nothing,
            // however long the wait.
            idle_ticks(&quiet, at(15, 0), at(18, 59)).await;
            let since = past_every_threshold(at(18, 59));
            quiet.fleet.set(vec![session("blocked", "task", since)]);
            quiet
                .assistant
                .tick(at(18, 59))
                .await
                .unwrap()
                .expect("a change");
            assert_eq!(
                last_cause(&quiet).await,
                Cause::Change,
                "239 minutes is no recheck"
            );
            idle_ticks(&quiet, at(18, 59), at(22, 59)).await;
            quiet
                .fleet
                .set(vec![session("working", "task", Some(at(22, 59)))]);
            quiet
                .assistant
                .tick(at(22, 59))
                .await
                .unwrap()
                .expect("a change");
            assert_eq!(last_cause(&quiet).await, Cause::Recheck, "240 minutes is");
            assert_eq!(wake_prompts(&quiet.harness).len(), 3);

            // 01:00Z is 10:00 in Seoul: the active recheck is an hour.
            let active = rig("assistant-recheck-active").await;
            active
                .fleet
                .set(vec![session("working", "task", Some(at(0, 0)))]);
            active
                .assistant
                .tick(at(1, 0))
                .await
                .unwrap()
                .expect("a first wake");
            idle_ticks(&active, at(1, 0), at(1, 59)).await;
            active
                .fleet
                .set(vec![session("blocked", "task", Some(at(1, 59)))]);
            active
                .assistant
                .tick(at(1, 59))
                .await
                .unwrap()
                .expect("a change");
            assert_eq!(last_cause(&active).await, Cause::Change);
            idle_ticks(&active, at(1, 59), at(2, 59)).await;
            active
                .fleet
                .set(vec![session("working", "task", Some(at(2, 59)))]);
            active
                .assistant
                .tick(at(2, 59))
                .await
                .unwrap()
                .expect("a change");
            assert_eq!(last_cause(&active).await, Cause::Recheck);
            assert_eq!(wake_prompts(&active.harness).len(), 3);
        })
        .await;
    }

    #[tokio::test]
    async fn a_follow_up_coming_due_wakes_the_project_once() {
        let rig = rig("assistant-follow-up").await;
        let refs: Vec<String> = Vec::new();
        project_record::add(
            &rig.pool,
            &project_record::NewEntry {
                project_id: &rig.project,
                kind: "risk",
                text: "check the release branch again",
                source: "observed",
                evidence: &refs,
                follow_up_at: Some(at(1, 30)),
            },
            project_record::Origin::Hub,
            at(0, 0),
        )
        .await
        .unwrap();
        rig.assistant
            .tick(at(1, 0))
            .await
            .unwrap()
            .expect("a first wake");
        assert_eq!(rig.assistant.tick(at(1, 29)).await.unwrap(), None);
        let due = rig.assistant.tick(at(1, 30)).await.unwrap();
        assert!(due.is_some());
        // The follow-up is now a due line, so the hash moved too: either cause wakes it once.
        assert_eq!(rig.assistant.tick(at(1, 31)).await.unwrap(), None);
        assert_eq!(wake_prompts(&rig.harness).len(), 2);
    }

    #[tokio::test]
    async fn a_failing_engine_backs_off() {
        let rig = rig("assistant-backoff").await;
        rig.harness.fail_launches(true);
        let first = rig.assistant.tick(at(1, 0)).await.unwrap().expect("a wake");
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!((last.id, last.outcome), (first, Some(Outcome::Failed)));
        assert_eq!(last.next_retry_at, Some(at(1, 5)));
        assert_eq!(rig.assistant.tick(at(1, 4)).await.unwrap(), None);
        let second = rig
            .assistant
            .tick(at(1, 5))
            .await
            .unwrap()
            .expect("a retry");
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!((last.id, last.outcome), (second, Some(Outcome::Failed)));
        assert_eq!(last.next_retry_at, Some(at(1, 15)), "then 10 minutes");
        assert_eq!(rig.assistant.tick(at(1, 14)).await.unwrap(), None);
        assert!(rig.assistant.tick(at(1, 15)).await.unwrap().is_some());
        assert_eq!(wakes_today(&rig.pool, at(1, 15)).await.unwrap(), 3);
        assert!(rig.harness.peer.of_type("prompt").is_empty());
    }

    #[tokio::test]
    async fn an_identical_reply_is_not_delivered_twice() {
        let rig = rig("assistant-repeat").await;
        // The scripted engine answers every RECORD_BLOCK message with the same reply: "seen"
        // and a record block adding one note.
        rig.fleet
            .set(vec![session("working", "RECORD_BLOCK task", None)]);
        rig.assistant.tick(at(1, 0)).await.unwrap().expect("a wake");
        let first = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!(first.outcome, Some(Outcome::Brief));
        rig.fleet
            .set(vec![session("blocked", "RECORD_BLOCK task", None)]);
        rig.assistant.tick(at(1, 5)).await.unwrap().expect("a wake");
        assert_eq!(wake_prompts(&rig.harness).len(), 2);
        let second = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!(second.outcome, Some(Outcome::Silent));
        assert_eq!(second.reply_hash, first.reply_hash);
        assert_eq!(first.reply_hash, Some(state_hash("seen")));
        let items: Vec<(String, String)> =
            sqlx::query_as("SELECT kind, text FROM supervisor_assistant_brief_items")
                .fetch_all(&rig.pool)
                .await
                .unwrap();
        assert_eq!(items, [("note".to_owned(), "seen".to_owned())]);
        let notes: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_project_record")
            .fetch_all(&rig.pool)
            .await
            .unwrap();
        assert_eq!(
            notes,
            ["n"],
            "every wake's directives apply, but an entry already open is not added twice"
        );
    }

    /// `seen`, then a record block adding the note `note`.
    fn seen_with(note: &str) -> String {
        format!(
            "seen\n{}\n{{\"add\":[{{\"kind\":\"note\",\"text\":\"{note}\",\"source\":\"observed\"}}]}}\n```",
            project_record::RECORD_FENCE
        )
    }

    #[tokio::test]
    async fn a_repeated_reply_still_applies_its_record_directives() {
        let rig = rig("assistant-repeat-record").await;
        let first = begin_wake(&rig.pool, &rig.project, "h1", "d", Cause::Change, at(1, 0))
            .await
            .unwrap();
        let outcome = rig
            .assistant
            .settle(
                first,
                &rig.project,
                None,
                &seen_with("first note"),
                at(1, 0),
            )
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Brief);
        let baseline = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!(baseline.reply_hash, Some(state_hash("seen")));
        let second = begin_wake(&rig.pool, &rig.project, "h2", "d", Cause::Change, at(1, 5))
            .await
            .unwrap();
        let outcome = rig
            .assistant
            .settle(
                second,
                &rig.project,
                Some(&baseline),
                &seen_with("second note"),
                at(1, 5),
            )
            .await
            .unwrap();
        assert_eq!(
            outcome,
            Outcome::Silent,
            "the same text is not delivered again"
        );
        let notes: Vec<String> =
            sqlx::query_scalar("SELECT text FROM supervisor_project_record ORDER BY id")
                .fetch_all(&rig.pool)
                .await
                .unwrap();
        assert_eq!(notes, ["first note", "second note"]);
        let items: Vec<String> =
            sqlx::query_scalar("SELECT text FROM supervisor_assistant_brief_items")
                .fetch_all(&rig.pool)
                .await
                .unwrap();
        assert_eq!(items, ["seen"]);
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!((last.id, last.outcome), (second, Some(Outcome::Silent)));
    }

    #[tokio::test]
    async fn every_failure_after_a_wake_began_backs_off() {
        let rig = rig("assistant-settle-fails").await;
        // The engine answers, but the wake cannot end other than failed.
        sqlx::query(
            "CREATE TRIGGER test_refuse_settle BEFORE UPDATE ON supervisor_assistant_wakes
             WHEN NEW.outcome <> 'failed'
             BEGIN SELECT RAISE(ABORT, 'the wake cannot settle'); END",
        )
        .execute(&rig.pool)
        .await
        .unwrap();
        let first = rig.assistant.tick(at(1, 0)).await.unwrap().expect("a wake");
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!((last.id, last.outcome), (first, Some(Outcome::Failed)));
        assert_eq!(last.next_retry_at, Some(at(1, 5)));
        assert_eq!(rig.assistant.tick(at(1, 4)).await.unwrap(), None);

        // Nor can it fail: the wake stays in flight, and still backs off from its start.
        sqlx::query("DROP TRIGGER test_refuse_settle")
            .execute(&rig.pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER test_refuse_end BEFORE UPDATE ON supervisor_assistant_wakes
             BEGIN SELECT RAISE(ABORT, 'the wake cannot end'); END",
        )
        .execute(&rig.pool)
        .await
        .unwrap();
        let second = rig
            .assistant
            .tick(at(1, 5))
            .await
            .unwrap()
            .expect("a retry");
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!(
            (last.id, last.finished_at, last.next_retry_at),
            (second, None, None)
        );
        for minute in 6..=9 {
            assert_eq!(rig.assistant.tick(at(1, minute)).await.unwrap(), None);
        }
        sqlx::query("DROP TRIGGER test_refuse_end")
            .execute(&rig.pool)
            .await
            .unwrap();
        let third = rig
            .assistant
            .tick(at(1, 10))
            .await
            .unwrap()
            .expect("a retry");
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!(last.id, third);
        assert!(last.finished_at.is_some());
        assert_ne!(last.outcome, Some(Outcome::Failed));
        assert_eq!(wake_prompts(&rig.harness).len(), 3);
    }

    #[tokio::test]
    async fn a_second_tick_while_a_wake_is_in_flight_does_nothing() {
        let rig = rig("assistant-concurrent").await;
        // The scripted engine holds a HANG turn open; the first wake never ends in this test.
        rig.fleet.set(vec![session("waiting", "HANG task", None)]);
        let first = rig.assistant.tick(at(1, 0));
        tokio::pin!(first);
        // The second tick comes once the held wake's own backoff (FIRST_RETRY from its start)
        // has passed, so only the in-process lock keeps it from a second assistant turn.
        let second = async {
            rig.harness
                .peer
                .wait_for("the first wake's prompt", |frames| {
                    frames.iter().any(|frame| frame["type"] == "prompt")
                })
                .await;
            rig.assistant.tick(at(1, 0) + FIRST_RETRY).await
        };
        tokio::select! {
            ended = &mut first => panic!("the held wake ended: {ended:?}"),
            second = second => assert_eq!(second.unwrap(), None),
        }
        assert_eq!(wake_prompts(&rig.harness).len(), 1);
        assert_eq!(wakes_today(&rig.pool, at(1, 5)).await.unwrap(), 1);
        let last = last_wake(&rig.pool, &rig.project).await.unwrap().unwrap();
        assert_eq!(last.finished_at, None, "the first wake is still in flight");
    }

    #[tokio::test]
    async fn a_wake_is_billed_to_the_project_wake_cause() {
        let rig = rig("assistant-usage").await;
        rig.assistant.tick(at(1, 0)).await.unwrap().expect("a wake");
        assert_eq!(wake_prompts(&rig.harness).len(), 1);
        // With no sink yet the call is kept; setting the sink writes it before returning.
        rig.assistant
            .supervisor
            .set_usage_sink(rig.pool.clone(), SupervisorRuntime::of_test_thread())
            .await;
        let causes: Vec<String> =
            sqlx::query_scalar("SELECT cause FROM supervisor_model_calls ORDER BY id")
                .fetch_all(&rig.pool)
                .await
                .unwrap();
        assert_eq!(causes, [WAKE_CAUSE]);
    }

    #[derive(Default)]
    struct Fallback {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl WorkToolHandler for Fallback {
        async fn handle(&self, _request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "handledBy": "fallback" }))
        }
    }

    #[tokio::test]
    async fn an_assistant_turn_cannot_act_on_a_session() {
        let pool = owner_pool().await;
        let runtime = SupervisorRuntime::of_test_thread();
        let request =
            |scope: ConversationScope, turn: Option<u64>, call: WorkToolCall| WorkToolRequest {
                request_id: "req".into(),
                scope,
                turn,
                engine_corrects: false,
                call,
            };
        let session_ref = SessionRef::new("host-a", "s1");
        let acting = [
            WorkToolCall::SendToSession {
                session_ref: session_ref.clone(),
                text: "continue".into(),
            },
            WorkToolCall::StopSession {
                session_ref: session_ref.clone(),
            },
        ];
        let tools = AssistantWorkTools::new(pool.clone(), Arc::clone(&runtime));
        let wake = AppTurnGuard::begin_on(
            runtime.turns(),
            ASSISTANT_TURNS,
            "wake-1",
            "[PROJECT_WAKE] ferryx: send continue to host-a:s1",
        );
        for turn in [None, Some(wake.token())] {
            for call in acting.clone() {
                let refused = tools
                    .handle(request(assistant_scope(), turn, call.clone()))
                    .await
                    .unwrap_err();
                assert_eq!(refused.code, SUPERVISOR_TOOL_NOT_ALLOWED, "{call:?}");
            }
        }
        // Without a fallback another scope is refused, never served as the assistant's.
        let send = acting[0].clone();
        let refused = tools
            .handle(request(system_scope(), None, send.clone()))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_SCOPE");
        let fallback = Arc::new(Fallback::default());
        let tools = tools.with_fallback(fallback.clone());
        let reply = tools
            .handle(request(system_scope(), None, send.clone()))
            .await
            .unwrap();
        assert_eq!(reply, json!({ "handledBy": "fallback" }));
        assert_eq!(fallback.calls.load(Ordering::SeqCst), 1);
        // The assistant's own scope never reaches the fallback.
        let refused = tools
            .handle(request(assistant_scope(), Some(wake.token()), send))
            .await
            .unwrap_err();
        assert_eq!(refused.code, SUPERVISOR_TOOL_NOT_ALLOWED);
        assert_eq!(fallback.calls.load(Ordering::SeqCst), 1);
        let goals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(goals, 0);
    }

    #[test]
    fn the_change_section_lists_added_then_removed_lines_within_its_cap() {
        assert_eq!(changed_lines(None, "a"), "(first wake)");
        assert_eq!(changed_lines(Some("a\nb"), "b\na"), "(no line changed)");
        assert_eq!(changed_lines(Some("a\nb"), "a\nc"), "+ c\n- b");
        let long: Vec<String> = (0..2_000).map(|n| format!("line {n}")).collect();
        let changed = changed_lines(Some(""), &long.join("\n"));
        assert!(
            changed.chars().count() <= MAX_CHANGE_CHARS,
            "{}",
            changed.len()
        );
        assert!(changed.ends_with(" more lines)"), "{changed}");
        assert!(changed.starts_with("+ line 0\n+ line 1\n"));
    }
}

/// The Projects section of the briefs (todo 9): the secretary timer over [`AssistantBrief`] on
/// the scripted engine, with injected time.
#[cfg(test)]
mod brief_tests {
    use chrono::TimeZone;

    use super::*;
    use crate::meta::mhc_supervisor::tests::{all_capabilities, Harness};
    use crate::secretary::runner;
    use crate::secretary::watch::tests::FakeProbe;
    use crate::secretary::{BriefTarget, Deps, Settings};
    use crate::supervisor::system_work::tests::owner_pool;

    const HOME: &str = "/home/owner/.omo";

    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, 0).unwrap()
    }

    /// 13:00 in Seoul on the 15th, the first default extra brief time.
    fn one_pm() -> DateTime<Utc> {
        at(4, 0)
    }

    /// 17:00 in Seoul on the 15th, the second default extra brief time.
    fn five_pm() -> DateTime<Utc> {
        at(8, 0)
    }

    /// 08:30 in Seoul on the 15th, the default morning brief time.
    fn morning() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 14, 23, 30, 0).unwrap()
    }

    /// Only the project brief windows run, and they go to the app.
    fn windows_only() -> Settings {
        Settings {
            brief_enabled: false,
            away_enabled: false,
            brief_target: BriefTarget::App,
            ..Settings::default()
        }
    }

    /// The morning brief and the project brief windows, to the app.
    fn with_morning() -> Settings {
        Settings {
            away_enabled: false,
            brief_target: BriefTarget::App,
            ..Settings::default()
        }
    }

    struct Rig {
        pool: SqlitePool,
        project: String,
        harness: Harness,
    }

    /// An enabled supervisor with the ferryx project and a scripted engine.
    async fn rig(tag: &str) -> Rig {
        let pool = owner_pool().await;
        settings::set_enabled(&pool, true, HOME).await.unwrap();
        let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_projects")
            .fetch_one(&pool)
            .await
            .unwrap();
        Rig {
            pool,
            project,
            harness: Harness::new(tag, all_capabilities()),
        }
    }

    /// The secretary's dependencies with a brief writer on `harness`'s engine; a restarted hub is
    /// a new harness over the same store.
    fn deps(pool: &SqlitePool, harness: &Harness) -> Deps {
        let supervisor = harness.supervisor();
        let runtime = SupervisorRuntime::of_test_thread();
        supervisor.set_work_handler(
            Arc::new(AssistantWorkTools::new(pool.clone(), Arc::clone(&runtime))),
            runtime,
        );
        let brief = AssistantBrief::new(pool.clone(), supervisor, Some(HOME.to_owned()));
        Deps {
            probe: Arc::new(FakeProbe::default()),
            projects: Some(Arc::new(brief)),
            ..Deps::default()
        }
    }

    async fn tick(
        pool: &SqlitePool,
        deps: &Deps,
        settings: &Settings,
        now: DateTime<Utc>,
    ) -> crate::error::Result<()> {
        runner::tick(
            pool,
            &SupervisorRuntime::of_test_thread(),
            None,
            settings,
            deps,
            now,
            chrono_tz::Asia::Seoul,
        )
        .await
    }

    /// Every prompt the engine received; each is a brief's.
    fn prompts(harness: &Harness) -> Vec<String> {
        let prompts: Vec<String> = harness
            .peer
            .of_type("prompt")
            .into_iter()
            .filter_map(|prompt| prompt["message"].as_str().map(str::to_owned))
            .collect();
        assert!(
            prompts.iter().all(|prompt| prompt.starts_with(BRIEF_TAG)),
            "{prompts:?}"
        );
        prompts
    }

    /// Holds a `kind` finding of `project` for the next brief.
    async fn hold(pool: &SqlitePool, project: &str, kind: &str, text: &str) {
        sqlx::query(
            "INSERT INTO supervisor_assistant_brief_items(project_id, kind, text, created_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(project)
        .bind(kind)
        .bind(text)
        .bind(stamp(at(0, 0)))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn undelivered(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT text FROM supervisor_assistant_brief_items
              WHERE delivered_at IS NULL ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn app_lines(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT text FROM supervisor_app_transcript WHERE role = 'supervisor' ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn claimed(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT job_id FROM secretary_occurrences ORDER BY job_id, due_at")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn refuse_app_lines(pool: &SqlitePool) {
        sqlx::query(
            "CREATE TRIGGER test_refuse_app_line BEFORE INSERT ON supervisor_app_transcript
             BEGIN SELECT RAISE(ABORT, 'the app line cannot be written'); END",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn allow_app_lines(pool: &SqlitePool) {
        sqlx::query("DROP TRIGGER test_refuse_app_line")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_brief_window_with_items_sends_one_brief() {
        let rig = rig("brief-window").await;
        let pool = &rig.pool;
        hold(pool, &rig.project, "opportunity", "PR 7 could merge").await;
        hold(pool, &rig.project, "dependency", "waits on the API change").await;
        let first = deps(pool, &rig.harness);
        let settings = windows_only();
        tick(pool, &first, &settings, one_pm() - TimeDelta::seconds(1))
            .await
            .unwrap();
        assert!(prompts(&rig.harness).is_empty(), "not before its time");
        tick(pool, &first, &settings, one_pm()).await.unwrap();
        tick(pool, &first, &settings, one_pm() + TimeDelta::seconds(30))
            .await
            .unwrap();
        let asked = prompts(&rig.harness);
        assert_eq!(asked.len(), 1, "{asked:?}");
        let prompt = &asked[0];
        let head = format!(
            "[PROJECT_BRIEF]\nWindow: 13:00 brief\n## ferryx\n{}",
            project_record::BLOCK_HEADER
        );
        assert!(prompt.starts_with(&head), "{prompt}");
        assert!(
            prompt.contains(
                "\nHeld for this brief:\n- [opportunity] PR 7 could merge\n\
                 - [dependency] waits on the API change"
            ),
            "{prompt}"
        );
        let lines = app_lines(pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        eprintln!("QA project brief window line:\n{}", lines[0]);
        assert!(
            lines[0].starts_with("프로젝트 브리핑 — 13:00\nanswer:[PROJECT_BRIEF]\n"),
            "{lines:?}"
        );
        assert!(undelivered(pool).await.is_empty());

        // A restarted hub (a new engine over the same store) never sends that window again.
        let restarted = Harness::new("brief-window-restart", all_capabilities());
        let again = deps(pool, &restarted);
        hold(pool, &rig.project, "opportunity", "a later finding").await;
        tick(pool, &again, &settings, one_pm() + TimeDelta::seconds(45))
            .await
            .unwrap();
        assert!(prompts(&restarted).is_empty());
        assert_eq!(app_lines(pool).await.len(), 1);

        // The next window carries only what came after.
        tick(pool, &again, &settings, five_pm()).await.unwrap();
        let later = prompts(&restarted);
        assert_eq!(later.len(), 1, "{later:?}");
        let head = "[PROJECT_BRIEF]\nWindow: 17:00 brief\n";
        assert!(later[0].starts_with(head), "{}", later[0]);
        assert!(later[0].contains("- [opportunity] a later finding"));
        assert!(!later[0].contains("PR 7 could merge"), "{}", later[0]);
        assert_eq!(app_lines(pool).await.len(), 2);
        assert!(undelivered(pool).await.is_empty());
        assert_eq!(
            claimed(pool).await,
            ["brief-projects-1300-app", "brief-projects-1700-app"]
        );
    }

    #[tokio::test]
    async fn an_empty_brief_window_sends_nothing() {
        let rig = rig("brief-empty").await;
        let pool = &rig.pool;
        // An open note is no reason for a brief; held items and open blockers or risks are.
        let refs: Vec<String> = Vec::new();
        project_record::add(
            pool,
            &project_record::NewEntry {
                project_id: &rig.project,
                kind: "note",
                text: "the release is on Friday",
                source: "observed",
                evidence: &refs,
                follow_up_at: None,
            },
            project_record::Origin::Hub,
            at(0, 0),
        )
        .await
        .unwrap();
        let deps = deps(pool, &rig.harness);
        let settings = windows_only();
        for now in [one_pm(), one_pm() + TimeDelta::seconds(30), five_pm()] {
            tick(pool, &deps, &settings, now).await.unwrap();
        }
        assert!(prompts(&rig.harness).is_empty(), "no model call");
        assert!(app_lines(pool).await.is_empty());
        assert!(claimed(pool).await.is_empty());

        // Held items the supervisor finds nothing in: one prompt, nothing sent, and the items
        // count as briefed (todo 14).
        hold(pool, &rig.project, "opportunity", "SAY_NOTHING about this").await;
        let next = one_pm() + TimeDelta::days(1);
        for now in [
            next,
            next + TimeDelta::seconds(30),
            next + TimeDelta::minutes(5),
        ] {
            tick(pool, &deps, &settings, now).await.unwrap();
        }
        assert_eq!(prompts(&rig.harness).len(), 1, "a window asks once");
        assert!(app_lines(pool).await.is_empty());
        assert!(claimed(pool).await.is_empty());
        assert!(undelivered(pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_morning_brief_ends_with_the_projects_section() {
        let rig = rig("brief-morning").await;
        let pool = &rig.pool;
        let refs = vec!["session:host-a/s1".to_owned()];
        let blocker = project_record::add(
            pool,
            &project_record::NewEntry {
                project_id: &rig.project,
                kind: "blocker",
                text: "s1 waits for the owner's answer",
                source: "observed",
                evidence: &refs,
                follow_up_at: None,
            },
            project_record::Origin::Hub,
            morning() - TimeDelta::hours(1),
        )
        .await
        .unwrap();
        hold(pool, &rig.project, "opportunity", "PR 7 could merge").await;
        let deps = deps(pool, &rig.harness);
        let settings = with_morning();
        tick(pool, &deps, &settings, morning()).await.unwrap();
        tick(pool, &deps, &settings, morning() + TimeDelta::seconds(20))
            .await
            .unwrap();
        let asked = prompts(&rig.harness);
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0].starts_with("[PROJECT_BRIEF]\nWindow: morning brief\n## ferryx\n"),
            "{}",
            asked[0]
        );
        assert!(
            asked[0].contains(&format!("R{blocker} [blocker|observed|")),
            "{}",
            asked[0]
        );
        let lines = app_lines(pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        let brief = &lines[0];
        eprintln!("QA morning brief with Projects:\n{brief}");
        assert!(brief.starts_with("아침 브리핑 — 12/15"), "{brief}");
        // The existing sections stay.
        assert!(brief.contains("오늘 일정"), "{brief}");
        assert!(
            brief.contains("\n프로젝트\nanswer:[PROJECT_BRIEF]\n"),
            "{brief}"
        );
        assert!(undelivered(pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_projects_section_that_cannot_be_kept_still_sends_the_morning_brief() {
        let rig = rig("brief-morning-unkept").await;
        let pool = &rig.pool;
        hold(pool, &rig.project, "opportunity", "PR 7 could merge").await;
        sqlx::query(
            "CREATE TRIGGER test_refuse_projects_asked BEFORE INSERT ON secretary_state
             WHEN NEW.key LIKE 'projects-asked:%'
             BEGIN SELECT RAISE(ABORT, 'the Projects section cannot be kept'); END",
        )
        .execute(pool)
        .await
        .unwrap();
        let deps = deps(pool, &rig.harness);
        tick(pool, &deps, &with_morning(), morning()).await.unwrap();
        let lines = app_lines(pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("아침 브리핑 — 12/15"), "{lines:?}");
        assert!(!lines[0].contains("\n프로젝트\n"), "{lines:?}");
        // The items were not sent, so a later brief carries them.
        assert_eq!(undelivered(pool).await, ["PR 7 could merge"]);
    }

    #[tokio::test]
    async fn a_failed_send_keeps_the_items_for_a_later_brief() {
        let rig = rig("brief-failed-send").await;
        let pool = &rig.pool;
        hold(pool, &rig.project, "opportunity", "PR 7 could merge").await;
        let deps = deps(pool, &rig.harness);
        let settings = windows_only();
        refuse_app_lines(pool).await;
        // A failed window send is logged, not returned, so the rest of the pass still runs.
        tick(pool, &deps, &settings, one_pm()).await.unwrap();
        assert!(app_lines(pool).await.is_empty());
        assert_eq!(undelivered(pool).await, ["PR 7 could merge"]);
        // A retry inside the window sends the section it was given: no second prompt.
        allow_app_lines(pool).await;
        tick(pool, &deps, &settings, one_pm() + TimeDelta::seconds(20))
            .await
            .unwrap();
        assert_eq!(prompts(&rig.harness).len(), 1);
        assert_eq!(app_lines(pool).await.len(), 1);
        assert!(undelivered(pool).await.is_empty());

        // A send still failing when its window passes leaves the items for a later brief.
        hold(pool, &rig.project, "dependency", "waits on the API change").await;
        refuse_app_lines(pool).await;
        tick(pool, &deps, &settings, five_pm()).await.unwrap();
        allow_app_lines(pool).await;
        tick(pool, &deps, &settings, five_pm() + TimeDelta::minutes(2))
            .await
            .unwrap();
        assert_eq!(prompts(&rig.harness).len(), 2);
        assert_eq!(app_lines(pool).await.len(), 1);
        assert_eq!(undelivered(pool).await, ["waits on the API change"]);
        tick(pool, &deps, &settings, one_pm() + TimeDelta::days(1))
            .await
            .unwrap();
        let asked = prompts(&rig.harness);
        assert_eq!(asked.len(), 3);
        assert!(asked[2].contains("- [dependency] waits on the API change"));
        assert!(undelivered(pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_paused_or_disabled_assistant_makes_no_brief_prompt() {
        let rig = rig("brief-off").await;
        let pool = &rig.pool;
        hold(pool, &rig.project, "opportunity", "PR 7 could merge").await;
        let deps = deps(pool, &rig.harness);
        let settings = with_morning();
        let day = TimeDelta::days(1);
        // Day 0 paused, day 1 the assistant off, day 2 the supervisor disabled.
        for offset in 0..3 {
            match offset {
                0 => crate::control::set_paused(pool, true).await.unwrap(),
                1 => {
                    crate::control::set_paused(pool, false).await.unwrap();
                    let off = settings::AssistantSettings {
                        enabled: false,
                        ..Default::default()
                    };
                    settings::set_assistant(pool, off).await.unwrap();
                }
                _ => {
                    settings::set_assistant(pool, settings::AssistantSettings::default())
                        .await
                        .unwrap();
                    settings::set_enabled(pool, false, HOME).await.unwrap();
                }
            }
            let shift = day * offset;
            for now in [morning() + shift, one_pm() + shift, five_pm() + shift] {
                tick(pool, &deps, &settings, now).await.unwrap();
            }
        }
        assert!(prompts(&rig.harness).is_empty(), "zero model calls");
        let lines = app_lines(pool).await;
        // The morning brief itself still goes, without the section.
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines.iter().all(|line| !line.contains("\n프로젝트\n")),
            "{lines:?}"
        );
        assert_eq!(undelivered(pool).await, ["PR 7 could merge"]);

        // Back on, the next window carries the item.
        settings::set_enabled(pool, true, HOME).await.unwrap();
        tick(pool, &deps, &settings, one_pm() + day * 3)
            .await
            .unwrap();
        assert_eq!(prompts(&rig.harness).len(), 1);
        assert!(undelivered(pool).await.is_empty());
    }

    async fn add_open(pool: &SqlitePool, project: &str, kind: &str, text: &str) -> i64 {
        let refs: Vec<String> = Vec::new();
        project_record::add(
            pool,
            &project_record::NewEntry {
                project_id: project,
                kind,
                text,
                source: "observed",
                evidence: &refs,
                follow_up_at: None,
            },
            project_record::Origin::Hub,
            morning() - TimeDelta::hours(1),
        )
        .await
        .unwrap()
    }

    /// An open blocker nothing changes is briefed once per brief kind (the morning brief, the
    /// extra windows) and then costs no model call; a held item or a new open entry is asked
    /// about again.
    #[tokio::test]
    async fn an_unchanged_record_is_briefed_once_per_brief_kind() {
        let rig = rig("brief-unchanged").await;
        let pool = &rig.pool;
        add_open(pool, &rig.project, "blocker", "s1 waits for an answer").await;
        let deps = deps(pool, &rig.harness);
        let settings = with_morning();
        let day = TimeDelta::days(1);
        for now in [morning(), one_pm(), five_pm()] {
            tick(pool, &deps, &settings, now).await.unwrap();
        }
        let asked = prompts(&rig.harness);
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].contains("Window: morning brief"), "{}", asked[0]);
        assert!(asked[1].contains("Window: 13:00 brief"), "{}", asked[1]);
        assert_eq!(app_lines(pool).await.len(), 2);

        // A whole day with nothing changed: no prompt; the morning brief goes without it.
        for now in [morning() + day, one_pm() + day, five_pm() + day] {
            tick(pool, &deps, &settings, now).await.unwrap();
        }
        assert_eq!(prompts(&rig.harness).len(), 2, "no model call");
        let lines = app_lines(pool).await;
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[2].starts_with("아침 브리핑"), "{}", lines[2]);
        assert!(!lines[2].contains("\n프로젝트\n"), "{}", lines[2]);

        // A held item is asked about though the record stands still.
        hold(pool, &rig.project, "opportunity", "PR 7 could merge").await;
        tick(pool, &deps, &settings, morning() + day * 2)
            .await
            .unwrap();
        assert_eq!(prompts(&rig.harness).len(), 3);
        assert!(undelivered(pool).await.is_empty());
        // So is a new open risk, once per kind.
        add_open(pool, &rig.project, "risk", "a fix may be lost").await;
        for now in [one_pm() + day * 2, five_pm() + day * 2] {
            tick(pool, &deps, &settings, now).await.unwrap();
        }
        let asked = prompts(&rig.harness);
        assert_eq!(asked.len(), 4, "{asked:?}");
        assert!(asked[3].contains("a fix may be lost"), "{}", asked[3]);
        tick(pool, &deps, &settings, morning() + day * 3)
            .await
            .unwrap();
        assert_eq!(
            prompts(&rig.harness).len(),
            5,
            "the morning kind had not carried it"
        );
    }
}
