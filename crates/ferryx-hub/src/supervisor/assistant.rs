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
use std::borrow::Cow;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use super::app_work::OwnerChannel;
use super::project_digest::MAX_TEXT_CHARS as MAX_DIGEST_CHARS;
use super::project_record::{self, Kind};
use super::system_work::system_scope;
use super::{settings, ChannelProvider, SupervisorError};
use crate::chat::reply::is_explicit_silence;
use crate::lanes::kibitzer::NudgeClock;
use crate::meta::mhc_profile::ConversationScope;
use crate::report_gate::state_hash;
use crate::secretary::deliver::{self as secretary_deliver, Delivery};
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
    /// The slow recheck found a change.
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

    /// The record kind a closed entry must have to silence this finding by its text.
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
        let word = word.trim_matches(|c: char| "()[]{}<>,.;!?`'\"".contains(c));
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

/// Whether an entry of `project_id`, of any kind, closed in the
/// [`project_record::CLOSED_LIKE_DAYS`] before `now` has one of `keys` as its evidence key.
async fn cites_closed(
    pool: &SqlitePool,
    project_id: &str,
    keys: &[String],
    now: DateTime<Utc>,
) -> Result<bool, SupervisorError> {
    let since = stamp(now - TimeDelta::days(project_record::CLOSED_LIKE_DAYS));
    for key in keys {
        let closed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM supervisor_project_record
                 WHERE project_id = ? AND evidence_key = ? AND closed_at >= ?)",
        )
        .bind(project_id)
        .bind(key)
        .bind(&since)
        .fetch_one(pool)
        .await?;
        if closed {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Applies the speak policy to the (record-block-free) `reply` of the in-flight wake `wake_id`
/// of `project_id` and ends the wake with the outcome.
///
/// An explicit silence or an empty reply says nothing. A finding is dropped when a recently
/// closed entry of its kind has the same text ([`project_record::is_closed_like`]) or a recently
/// closed entry of any kind cites one of its evidence refs. Blockers and risks are sent at once,
/// as one message, through the secretary delivery to the brief targets (`home_session` is the
/// owner's home chat session) under occurrence `assistant-<wake id>`, unless it is quiet hours
/// or the day's interrupts are spent. Every other finding becomes a brief item.
///
/// The brief items and the outcome are written together after the send. Once any target got
/// the message the wake ends as [`Outcome::Interrupt`], even when another target or the brief
/// write fails (logged), so the day's cap counts what the owner was sent.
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
            let closed = project_record::is_closed_like(
                pool,
                project_id,
                finding.record_kind(),
                &finding.text,
                None,
                now,
            )
            .await?;
            let keys = evidence_in(&finding.text);
            if closed || cites_closed(pool, project_id, &keys, now).await? {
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
        finish_wake(pool, wake_id, Outcome::Interrupt, reply_hash, now).await?;
    }
    Ok(outcome)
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
        // The closed blocker's evidence silences any kind of finding, wherever the ref sits.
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
