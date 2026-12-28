//! Known outages, reported once and again only on a state change (docs/design/hub-owner-reporting.md section 5).
//!
//! A failing job or login is an `outages` row keyed by `(subject, cause)`. A failure is
//! reported once it was observed [`FAIL_OBSERVATIONS`] times in a row; repeated failures then
//! only move `last_seen`. A recovery is reported once it held for [`RECOVER_OBSERVATIONS`]
//! clean observations in a row. A relapse within [`FLAP_WINDOW_MINUTES`] of the last reported
//! change is a flap: no new notice, the original alert is edited with the flap count instead,
//! and so is a later recovery of the same flapping episode. A new cause is a new row.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::error::Result;
use crate::storage::WriteTx;

/// Consecutive failing observations before the failure is reported.
pub const FAIL_OBSERVATIONS: i64 = 2;
/// Consecutive clean observations before the recovery is reported.
pub const RECOVER_OBSERVATIONS: i64 = 2;
/// A failure (or a recovery) this old is confirmed without a second observation.
pub const CONFIRM_AFTER_MINUTES: i64 = 10;
/// A relapse this soon after the last reported change edits the original alert.
pub const FLAP_WINDOW_MINUTES: i64 = 60;
/// The first characters of the flap line an edited alert ends with.
pub const FLAP_MARKER: &str = "🔁 ";

/// The outage state a notice reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutageState {
    Active,
    Recovered,
}

impl OutageState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Recovered => "recovered",
        }
    }
}

/// One owner-facing outage message, in the owner's language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub body: String,
    pub state: OutageState,
}

/// The report-gate topic the alerts of `subject` are posted under, so a flap finds and edits
/// the original alert.
pub fn alert_topic(subject: &str) -> String {
    format!("cron-outage:{subject}")
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn active_body(subject: &str, cause: &str) -> String {
    crate::locale::text(
        &format!(
            "{subject}이(가) 실패하고 있습니다. 원인: {cause}. 복구되면 한 번 더 알려드리겠습니다."
        ),
        &format!(
            "{subject} is failing. Cause: {cause}. I will tell you once more when it recovers."
        ),
    )
}

fn recovered_body(subject: &str, cause: &str) -> String {
    crate::locale::text(
        &format!("{subject}이(가) 복구되었습니다. (이전 원인: {cause})"),
        &format!("{subject} has recovered. (Previous cause: {cause})"),
    )
}

fn flap_line(flaps: i64, failing: bool) -> String {
    let (now_ko, now_en) = if failing {
        ("지금 다시 실패하고 있습니다", "It is failing again now")
    } else {
        ("지금은 복구된 상태입니다", "It is recovered now")
    };
    crate::locale::text(
        &format!("{FLAP_MARKER}그 뒤로 실패와 복구가 {flaps}번 반복됐습니다. {now_ko}. 새 알림 대신 이 메시지를 고칩니다."),
        &format!("{FLAP_MARKER}It has failed and recovered {flaps} more time(s) since. {now_en}. I am updating this message instead of sending new alerts."),
    )
}

/// Edits the episode's original alert with its flap count. Never fails the observation: the
/// state change is already recorded, and a missed edit only leaves the older count showing.
async fn amend_alert(
    pool: &SqlitePool,
    subject: &str,
    alerted_at: Option<&str>,
    flaps: i64,
    failing: bool,
) {
    let Some(alerted_at) = alerted_at else {
        return;
    };
    let line = flap_line(flaps, failing);
    match crate::owner_alert::amend_alert(
        pool,
        &alert_topic(subject),
        alerted_at,
        FLAP_MARKER,
        &line,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => tracing::debug!(
            subject,
            flaps,
            "no posted outage alert to edit for this flap"
        ),
        Err(error) => {
            tracing::warn!(%error, subject, flaps, "outage alert was not edited for this flap")
        }
    }
}

/// A flap edit to make once the observation is committed: subject, alerted_at, flaps, failing.
type Amend = (String, Option<String>, i64, bool);

/// Records one observation of `subject` and returns the notice to send, if the reported state
/// changed. See [`observe_final`].
pub async fn observe(
    pool: &SqlitePool,
    subject: &str,
    cause: &str,
    failing: bool,
    now: DateTime<Utc>,
) -> Result<Option<Notice>> {
    observe_final(pool, subject, cause, failing, false, now).await
}

/// Records one observation of `subject`. `failing` with `cause` opens or refreshes the
/// `(subject, cause)` row; the failure streak is the subject's, whatever its causes, and any
/// failure ends a running recovery streak. A failure is confirmed at [`FAIL_OBSERVATIONS`] in a
/// row, [`CONFIRM_AFTER_MINUTES`] after the subject started failing, or at once when `last`
/// (no later observation is coming, e.g. a one-shot job). A success (`failing == false`)
/// counts toward the recovery of every active row of `subject`; `cause` is then ignored, and
/// `last` reports a reported failure recovered at once (a caller that already debounced the
/// recovery itself, e.g. the disk watermark's re-arm level).
pub async fn observe_final(
    pool: &SqlitePool,
    subject: &str,
    cause: &str,
    failing: bool,
    last: bool,
    now: DateTime<Utc>,
) -> Result<Option<Notice>> {
    let at = stamp(now);
    let mut tx = pool.begin_write().await?;
    let mut amend = None;
    let notice = if failing {
        fail_in(&mut tx, subject, cause, last, now, &at, &mut amend).await?
    } else {
        recover_in(
            &mut tx,
            subject,
            &at,
            &if last {
                at.clone()
            } else {
                stamp(now - Duration::minutes(CONFIRM_AFTER_MINUTES))
            },
            &mut amend,
        )
        .await?
    };
    tx.commit().await?;
    if let Some((subject, alerted_at, flaps, failing)) = amend {
        amend_alert(pool, &subject, alerted_at.as_deref(), flaps, failing).await;
    }
    Ok(notice)
}

async fn fail_in(
    tx: &mut sqlx::SqliteConnection,
    subject: &str,
    cause: &str,
    last: bool,
    now: DateTime<Utc>,
    at: &str,
    amend: &mut Option<Amend>,
) -> Result<Option<Notice>> {
    let (prior, since): (i64, Option<String>) = sqlx::query_as(
        "SELECT COALESCE(MAX(fail_streak), 0), MIN(CASE WHEN fail_streak > 0 THEN failing_since END)
           FROM outages WHERE subject = ? AND state = 'active'",
    )
    .bind(subject)
    .fetch_one(&mut *tx)
    .await?;
    let streak = prior + 1;
    let since = since.unwrap_or_else(|| at.to_owned());
    sqlx::query(
        "UPDATE outages SET ok_streak = 0, ok_since = NULL WHERE subject = ? AND state = 'active'",
    )
    .bind(subject)
    .execute(&mut *tx)
    .await?;
    let row = sqlx::query(
        "SELECT id, state, reported_at, last_reported_state, flap_count, alerted_at
           FROM outages WHERE subject = ? AND cause = ?",
    )
    .bind(subject)
    .bind(cause)
    .fetch_optional(&mut *tx)
    .await?;
    let id = match &row {
        Some(row) => row.get::<String, _>("id"),
        None => {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO outages(id, subject, cause, state, first_seen, last_seen) VALUES(?,?,?,'active',?,?)",
            )
            .bind(&id)
            .bind(subject)
            .bind(cause)
            .bind(at)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            id
        }
    };
    sqlx::query(
        "UPDATE outages SET fail_streak = ?, failing_since = ?, last_seen = ? WHERE id = ?",
    )
    .bind(streak)
    .bind(&since)
    .bind(at)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    if let Some(row) = &row {
        let reported: Option<String> = row.get("reported_at");
        if row.get::<String, _>("state") == "active" && reported.is_some() {
            return Ok(None);
        }
        if row.get::<String, _>("state") == "recovered" {
            let alerted_at: Option<String> = row.get("alerted_at");
            let flapping = row
                .get::<Option<String>, _>("last_reported_state")
                .as_deref()
                == Some("recovered")
                && alerted_at.is_some()
                && reported
                    .as_deref()
                    .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                    .is_some_and(|last| {
                        now - last.with_timezone(&Utc) <= Duration::minutes(FLAP_WINDOW_MINUTES)
                    });
            if flapping {
                let flaps = row.get::<i64, _>("flap_count") + 1;
                sqlx::query(
                    "UPDATE outages SET state = 'active', reported_at = ?, last_reported_state = 'active',
                            flap_count = ? WHERE id = ?",
                )
                .bind(at)
                .bind(flaps)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
                *amend = Some((subject.to_owned(), alerted_at, flaps, true));
                return Ok(None);
            }
            // A relapse after the flap window, or after a failure never reported, is a new
            // episode that has to be confirmed like the first one.
            sqlx::query(
                "UPDATE outages SET state = 'active', first_seen = ?, reported_at = NULL,
                        last_reported_state = NULL, flap_count = 0, alerted_at = NULL WHERE id = ?",
            )
            .bind(at)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        }
    }
    let due = streak >= FAIL_OBSERVATIONS || last || is_due(&since, now);
    if !due {
        return Ok(None);
    }
    confirm_failure_in(tx, &id, at).await?;
    Ok(Some(Notice {
        body: active_body(subject, cause),
        state: OutageState::Active,
    }))
}

fn is_due(since: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(since).is_ok_and(|since| {
        now - since.with_timezone(&Utc) >= Duration::minutes(CONFIRM_AFTER_MINUTES)
    })
}

async fn confirm_failure_in(tx: &mut sqlx::SqliteConnection, id: &str, at: &str) -> Result<()> {
    sqlx::query(
        "UPDATE outages SET reported_at = ?, last_reported_state = 'active', alerted_at = ?, flap_count = 0
          WHERE id = ?",
    )
    .bind(at)
    .bind(at)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// A clean observation: the subject's failure streak ends, a failure never reported closes
/// silently, and a reported one recovers at [`RECOVER_OBSERVATIONS`] clean observations in a row
/// or once it has been clean since `cutoff` ([`CONFIRM_AFTER_MINUTES`] ago).
async fn recover_in(
    tx: &mut sqlx::SqliteConnection,
    subject: &str,
    at: &str,
    cutoff: &str,
    amend: &mut Option<Amend>,
) -> Result<Option<Notice>> {
    sqlx::query(
        "UPDATE outages SET state = 'recovered', last_seen = ?, fail_streak = 0, failing_since = NULL,
                ok_streak = 0, ok_since = NULL
          WHERE subject = ? AND state = 'active' AND reported_at IS NULL",
    )
    .bind(at)
    .bind(subject)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE outages SET fail_streak = 0, failing_since = NULL, ok_streak = ok_streak + 1,
                ok_since = COALESCE(ok_since, ?), last_seen = ?
          WHERE subject = ? AND state = 'active'",
    )
    .bind(at)
    .bind(at)
    .bind(subject)
    .execute(&mut *tx)
    .await?;
    close_recovered_in(tx, Some(subject), at, cutoff, amend).await
}

/// Closes the reported outages (of `subject`, or every subject) whose recovery held for
/// [`RECOVER_OBSERVATIONS`] or since `cutoff`. A flapping episode only edits its alert.
async fn close_recovered_in(
    tx: &mut sqlx::SqliteConnection,
    subject: Option<&str>,
    at: &str,
    cutoff: &str,
    amend: &mut Option<Amend>,
) -> Result<Option<Notice>> {
    let rows = sqlx::query(
        "SELECT id, subject, cause, flap_count, alerted_at FROM outages
          WHERE state = 'active' AND reported_at IS NOT NULL AND ok_streak > 0
            AND (? IS NULL OR subject = ?)
            AND (ok_streak >= ? OR julianday(ok_since) <= julianday(?))
          ORDER BY first_seen",
    )
    .bind(subject)
    .bind(subject)
    .bind(RECOVER_OBSERVATIONS)
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await?;
    let mut recovered = Vec::new();
    let mut named = None;
    for row in rows {
        sqlx::query(
            "UPDATE outages SET state = 'recovered', reported_at = ?, last_reported_state = 'recovered',
                    ok_streak = 0, ok_since = NULL WHERE id = ?",
        )
        .bind(at)
        .bind(row.get::<String, _>("id"))
        .execute(&mut *tx)
        .await?;
        let flaps: i64 = row.get("flap_count");
        let of: String = row.get("subject");
        if flaps == 0 {
            recovered.push(row.get::<String, _>("cause"));
            named = Some(of);
        } else {
            *amend = Some((of, row.get("alerted_at"), flaps, false));
        }
    }
    Ok(named.map(|subject| Notice {
        body: recovered_body(&subject, &recovered.join(", ")),
        state: OutageState::Recovered,
    }))
}

/// The time-based half of the hysteresis, for a periodic sweep: a failure [`CONFIRM_AFTER_MINUTES`]
/// old is confirmed although no second observation came (a daily job), and a recovery clean for as
/// long is reported. Only the outages of `subjects` are swept; any other subject is left to its
/// own caller. Returns `(subject, cause, notice)` per changed outage; the cause of a confirmed
/// failure is the subject's latest one.
pub async fn confirm_due(
    pool: &SqlitePool,
    subjects: &[String],
    now: DateTime<Utc>,
) -> Result<Vec<(String, String, Notice)>> {
    let scope = serde_json::to_string(subjects)
        .map_err(|error| crate::HubError::message(error.to_string()))?;
    let at = stamp(now);
    let cutoff = stamp(now - Duration::minutes(CONFIRM_AFTER_MINUTES));
    let mut tx = pool.begin_write().await?;
    let due: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, subject, cause FROM outages
          WHERE state = 'active' AND reported_at IS NULL AND fail_streak > 0
            AND julianday(failing_since) <= julianday(?)
            AND subject IN (SELECT value FROM json_each(?))
          ORDER BY subject, last_seen DESC",
    )
    .bind(&cutoff)
    .bind(&scope)
    .fetch_all(&mut *tx)
    .await?;
    let mut notices: Vec<(String, String, Notice)> = Vec::new();
    for (id, subject, cause) in due {
        confirm_failure_in(&mut tx, &id, &at).await?;
        if notices.last().is_none_or(|(last, _, _)| *last != subject) {
            let body = active_body(&subject, &cause);
            notices.push((
                subject,
                cause,
                Notice {
                    body,
                    state: OutageState::Active,
                },
            ));
        }
    }
    let subjects: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT subject FROM outages WHERE state = 'active' AND reported_at IS NOT NULL
            AND ok_streak > 0 AND julianday(ok_since) <= julianday(?)
            AND subject IN (SELECT value FROM json_each(?))",
    )
    .bind(&cutoff)
    .bind(&scope)
    .fetch_all(&mut *tx)
    .await?;
    let mut amends = Vec::new();
    for subject in subjects {
        let mut amend = None;
        if let Some(notice) =
            close_recovered_in(&mut tx, Some(&subject), &at, &cutoff, &mut amend).await?
        {
            notices.push((subject, String::new(), notice));
        }
        amends.extend(amend);
    }
    tx.commit().await?;
    for (subject, alerted_at, flaps, failing) in amends {
        amend_alert(pool, &subject, alerted_at.as_deref(), flaps, failing).await;
    }
    Ok(notices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("test timestamp")
            .with_timezone(&Utc)
    }

    async fn fail_twice(
        pool: &SqlitePool,
        subject: &str,
        cause: &str,
        first: &str,
        second: &str,
    ) -> Notice {
        assert_eq!(
            observe(pool, subject, cause, true, at(first))
                .await
                .expect("first failure"),
            None,
            "one failed observation is no alert"
        );
        observe(pool, subject, cause, true, at(second))
            .await
            .expect("second failure")
            .expect("a second failed observation in a row is the alert")
    }

    async fn recover_twice(
        pool: &SqlitePool,
        subject: &str,
        first: &str,
        second: &str,
    ) -> Option<Notice> {
        assert_eq!(
            observe(pool, subject, "", false, at(first))
                .await
                .expect("first clean run"),
            None,
            "one clean observation is no recovery"
        );
        observe(pool, subject, "", false, at(second))
            .await
            .expect("second clean run")
    }

    #[tokio::test]
    async fn repeated_failure_reports_once_and_again_on_recovery() {
        let pool = crate::storage::memory().await.expect("memory pool");
        let subject = "Freelancer";
        let cause = "로그아웃됨 (다시 로그인 필요)";

        let first = fail_twice(
            &pool,
            subject,
            cause,
            "2026-10-28T00:00:00Z",
            "2026-10-28T00:10:00Z",
        )
        .await;
        assert_eq!(first.state, OutageState::Active);
        assert!(first.body.contains("Freelancer"));
        assert!(first.body.contains("로그인"));
        // The notice states the cause and the recovery promise; it gives the owner no order.
        assert!(!first.body.contains("처리해 주세요"), "{}", first.body);
        assert!(
            first.body.contains("복구되면 한 번 더 알려드리겠습니다"),
            "{}",
            first.body
        );

        for hour in 1..5 {
            let repeated = observe(
                &pool,
                subject,
                cause,
                true,
                at(&format!("2026-10-28T0{hour}:00:00Z")),
            )
            .await
            .expect("repeated failure");
            assert_eq!(repeated, None);
        }
        let last_seen: String =
            sqlx::query_scalar("SELECT last_seen FROM outages WHERE subject = ? AND cause = ?")
                .bind(subject)
                .bind(cause)
                .fetch_one(&pool)
                .await
                .expect("last_seen");
        assert_eq!(last_seen, "2026-10-28T04:00:00Z");

        // The subject is already failing: a new cause is confirmed on its first observation.
        let other = observe(
            &pool,
            subject,
            "2FA 코드 필요",
            true,
            at("2026-10-28T05:00:00Z"),
        )
        .await
        .expect("new cause")
        .expect("a new cause of a failing subject is reported");
        assert_eq!(other.state, OutageState::Active);

        let recovered = recover_twice(
            &pool,
            subject,
            "2026-10-29T00:00:00Z",
            "2026-10-29T00:10:00Z",
        )
        .await
        .expect("recovery is reported");
        assert_eq!(recovered.state, OutageState::Recovered);
        assert!(recovered.body.contains("복구"));

        assert_eq!(
            observe(&pool, subject, "", false, at("2026-10-29T01:00:00Z"))
                .await
                .expect("still healthy"),
            None
        );

        // Past the flap window a relapse is a new outage, confirmed like the first one.
        let again = fail_twice(
            &pool,
            subject,
            cause,
            "2026-10-30T00:00:00Z",
            "2026-10-30T00:10:00Z",
        )
        .await;
        assert_eq!(again.state, OutageState::Active);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outages WHERE subject = ?")
            .bind(subject)
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(rows, 2);
    }

    /// One failed observation is no alert, and a clean run before the second one ends it
    /// silently; two in a row are one alert. A recovery needs two clean runs in a row: a
    /// failure between them keeps the outage open without a new alert.
    #[tokio::test]
    async fn hysteresis_one_failure_is_no_alert_two_are_one_and_recovery_needs_two() {
        let pool = crate::storage::memory().await.expect("memory pool");
        let (subject, cause) = ("nightly", "disk full");
        let seen = |stamp: &'static str, failing: bool| {
            let pool = pool.clone();
            async move {
                observe(&pool, subject, cause, failing, at(stamp))
                    .await
                    .expect("observe")
            }
        };
        assert_eq!(
            seen("2026-12-08T00:00:00Z", true).await,
            None,
            "a single failure"
        );
        assert_eq!(
            seen("2026-12-08T00:01:00Z", false).await,
            None,
            "an unreported failure ends silently"
        );
        assert_eq!(
            seen("2026-12-08T00:02:00Z", true).await,
            None,
            "the streak starts over"
        );
        let alert = seen("2026-12-08T00:03:00Z", true)
            .await
            .expect("two failures in a row");
        assert_eq!(alert.state, OutageState::Active);
        assert_eq!(
            seen("2026-12-08T00:04:00Z", true).await,
            None,
            "a repeat is not news"
        );
        assert_eq!(
            seen("2026-12-08T00:05:00Z", false).await,
            None,
            "one clean run"
        );
        assert_eq!(
            seen("2026-12-08T00:06:00Z", true).await,
            None,
            "a blip keeps the outage open"
        );
        assert_eq!(
            seen("2026-12-08T00:07:00Z", false).await,
            None,
            "the clean streak starts over"
        );
        let recovered = seen("2026-12-08T00:08:00Z", false)
            .await
            .expect("two clean runs in a row");
        assert_eq!(recovered.state, OutageState::Recovered);
        let row: (String, Option<String>, String) = sqlx::query_as(
            "SELECT state, last_reported_state, alerted_at FROM outages WHERE subject = ?",
        )
        .bind(subject)
        .fetch_one(&pool)
        .await
        .expect("row");
        eprintln!("outage row after recovery: {row:?}");
        assert_eq!(
            row,
            (
                "recovered".into(),
                Some("recovered".into()),
                "2026-12-08T00:03:00Z".into()
            )
        );
    }

    /// The verification gaps of the plan's "(or 10 minutes)": a one-shot alerts at once, a
    /// failure or recovery 10 minutes old is confirmed by the sweep, a cause that changes every
    /// run still alerts (with the latest cause), and a failure between clean runs resets the
    /// recovery streak.
    #[tokio::test]
    async fn hysteresis_time_last_observation_changing_causes_and_reset() {
        let pool = crate::storage::memory().await.expect("memory pool");
        let once = observe_final(
            &pool,
            "once-job",
            "boom",
            true,
            true,
            at("2026-12-08T00:00:00Z"),
        )
        .await
        .expect("observe");
        assert_eq!(
            once.map(|notice| notice.state),
            Some(OutageState::Active),
            "no later run: alert now"
        );

        let swept = vec!["daily".to_owned()];
        assert_eq!(
            observe(&pool, "daily", "boom", true, at("2026-12-08T00:00:00Z"))
                .await
                .unwrap(),
            None
        );
        assert!(confirm_due(&pool, &swept, at("2026-12-08T00:09:59Z"))
            .await
            .unwrap()
            .is_empty());
        let due = confirm_due(&pool, &swept, at("2026-12-08T00:10:00Z"))
            .await
            .unwrap();
        eprintln!("sweep after 10 minutes: {due:?}");
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(
            (due[0].0.as_str(), due[0].1.as_str(), due[0].2.state),
            ("daily", "boom", OutageState::Active)
        );
        assert!(
            confirm_due(&pool, &swept, at("2026-12-08T00:20:00Z"))
                .await
                .unwrap()
                .is_empty(),
            "confirmed once"
        );
        assert_eq!(
            observe(&pool, "daily", "", false, at("2026-12-09T00:00:00Z"))
                .await
                .unwrap(),
            None
        );
        let due = confirm_due(&pool, &swept, at("2026-12-09T00:10:00Z"))
            .await
            .unwrap();
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(due[0].2.state, OutageState::Recovered);

        assert_eq!(
            observe(&pool, "flaky", "cause A", true, at("2026-12-08T01:00:00Z"))
                .await
                .unwrap(),
            None
        );
        let changed = observe(&pool, "flaky", "cause B", true, at("2026-12-08T01:01:00Z"))
            .await
            .unwrap()
            .expect("a second failure in a row alerts whatever its cause");
        assert!(changed.body.contains("cause B"), "{}", changed.body);

        for (stamp, failing, cause) in [
            ("01:02", false, ""),
            ("01:03", true, "cause C"),
            ("01:04", false, ""),
        ] {
            let notice = observe(
                &pool,
                "flaky",
                cause,
                failing,
                at(&format!("2026-12-08T{stamp}:00Z")),
            )
            .await
            .unwrap();
            assert_eq!(notice, None, "ok, fail(C), ok is no recovery ({stamp})");
        }
        let states: Vec<(String, String)> = sqlx::query_as(
            "SELECT cause, state FROM outages WHERE subject = 'flaky' ORDER BY cause",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        eprintln!("flaky rows after ok, fail(C), ok: {states:?}");
        assert!(
            states.contains(&("cause B".into(), "active".into())),
            "{states:?}"
        );
    }

    #[tokio::test]
    async fn an_english_owner_reads_outage_notices_in_english() {
        crate::locale::scope(crate::locale::OwnerLocale::english_utc(), async {
            let pool = crate::storage::memory().await.expect("memory pool");
            let first = fail_twice(
                &pool,
                "nightly",
                "disk full",
                "2026-10-28T00:00:00Z",
                "2026-10-28T00:01:00Z",
            )
            .await;
            assert_eq!(
                first.body,
                "nightly is failing. Cause: disk full. I will tell you once more when it recovers."
            );
            let recovered = recover_twice(
                &pool,
                "nightly",
                "2026-10-28T01:00:00Z",
                "2026-10-28T01:01:00Z",
            )
            .await
            .expect("reported");
            assert_eq!(
                recovered.body,
                "nightly has recovered. (Previous cause: disk full)"
            );
            assert!(!recovered.body.chars().any(crate::locale::is_hangul));
            let flap = flap_line(2, true);
            assert!(flap.starts_with(FLAP_MARKER), "{flap}");
            assert!(!flap.chars().any(crate::locale::is_hangul), "{flap}");
        })
        .await;
    }
}
