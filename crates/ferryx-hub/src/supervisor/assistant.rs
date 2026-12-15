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
use std::borrow::Cow;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use super::app_work::OwnerChannel;
use super::project_digest::MAX_TEXT_CHARS as MAX_DIGEST_CHARS;
use super::system_work::system_scope;
use super::{ChannelProvider, SupervisorError};
use crate::meta::mhc_profile::ConversationScope;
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
    require_in_flight(&mut tx, wake_id).await?;
    sqlx::query(
        "UPDATE supervisor_assistant_wakes
            SET finished_at = ?, outcome = ?, reply_hash = ?
          WHERE id = ? AND finished_at IS NULL",
    )
    .bind(stamp(now))
    .bind(outcome.as_str())
    .bind(reply_hash)
    .bind(wake_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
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
