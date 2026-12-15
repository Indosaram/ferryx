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

/// Consecutive failing observations before the failure is reported.
pub const FAIL_OBSERVATIONS: i64 = 2;
/// Consecutive clean observations before the recovery is reported.
pub const RECOVER_OBSERVATIONS: i64 = 2;
/// A relapse this soon after the last reported change edits the original alert.
pub const FLAP_WINDOW_MINUTES: i64 = 60;
/// The first characters of the flap line an edited alert ends with.
const FLAP_MARKER: &str = "🔁 ";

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

/// Records one observation of `subject` and returns the notice to send, if the reported state
/// changed.
///
/// `failing` with `cause` opens or refreshes the `(subject, cause)` row. A success
/// (`failing == false`) counts toward the recovery of every active row of `subject`; `cause`
/// is then ignored.
pub async fn observe(
    pool: &SqlitePool,
    subject: &str,
    cause: &str,
    failing: bool,
    now: DateTime<Utc>,
) -> Result<Option<Notice>> {
    let at = stamp(now);
    if !failing {
        return recover(pool, subject, &at).await;
    }
    loop {
        let existing = sqlx::query(
            "SELECT id, state, reported_at, last_reported_state, fail_streak, flap_count, alerted_at
               FROM outages WHERE subject = ? AND cause = ?",
        )
        .bind(subject)
        .bind(cause)
        .fetch_optional(pool)
        .await?;
        let Some(row) = existing else {
            let inserted = sqlx::query(
                "INSERT INTO outages(id, subject, cause, state, first_seen, last_seen, fail_streak)
                 VALUES(?,?,?,'active',?,?,1)
                 ON CONFLICT(subject, cause) DO NOTHING",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(subject)
            .bind(cause)
            .bind(&at)
            .bind(&at)
            .execute(pool)
            .await?;
            if inserted.rows_affected() == 1 {
                return Ok(None);
            }
            // A concurrent writer inserted first: this observation counts on its row.
            continue;
        };
        let id: String = row.get("id");
        let reported: Option<String> = row.get("reported_at");
        let alerted_at: Option<String> = row.get("alerted_at");
        if row.get::<String, _>("state") == "active" {
            if reported.is_some() {
                // Already reported: a repeat only moves `last_seen` and breaks a recovery streak.
                sqlx::query("UPDATE outages SET last_seen = ?, ok_streak = 0 WHERE id = ?")
                    .bind(&at)
                    .bind(&id)
                    .execute(pool)
                    .await?;
                return Ok(None);
            }
            let streak: i64 = row.get("fail_streak");
            let next = streak + 1;
            let confirmed = next >= FAIL_OBSERVATIONS;
            let moved = sqlx::query(
                "UPDATE outages SET fail_streak = ?, last_seen = ?,
                        reported_at = CASE WHEN ? THEN ? END,
                        last_reported_state = CASE WHEN ? THEN 'active' END,
                        alerted_at = CASE WHEN ? THEN ? END, flap_count = 0
                  WHERE id = ? AND state = 'active' AND reported_at IS NULL AND fail_streak = ?",
            )
            .bind(next)
            .bind(&at)
            .bind(confirmed)
            .bind(&at)
            .bind(confirmed)
            .bind(confirmed)
            .bind(&at)
            .bind(&id)
            .bind(streak)
            .execute(pool)
            .await?;
            if moved.rows_affected() == 0 {
                continue;
            }
            return Ok(confirmed.then(|| Notice {
                body: active_body(subject, cause),
                state: OutageState::Active,
            }));
        }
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
            let relapsed = sqlx::query(
                "UPDATE outages SET state = 'active', last_seen = ?, reported_at = ?,
                        last_reported_state = 'active', flap_count = ?, ok_streak = 0
                  WHERE id = ? AND state = 'recovered'",
            )
            .bind(&at)
            .bind(&at)
            .bind(flaps)
            .bind(&id)
            .execute(pool)
            .await?;
            if relapsed.rows_affected() == 0 {
                continue;
            }
            amend_alert(pool, subject, alerted_at.as_deref(), flaps, true).await;
            return Ok(None);
        }
        // A relapse after the flap window, or after a failure that was never reported, starts
        // a new episode that has to be confirmed like the first one.
        let reopened = sqlx::query(
            "UPDATE outages SET state = 'active', first_seen = ?, last_seen = ?, reported_at = NULL,
                    last_reported_state = NULL, fail_streak = 1, ok_streak = 0, flap_count = 0,
                    alerted_at = NULL
              WHERE id = ? AND state = 'recovered'",
        )
        .bind(&at)
        .bind(&at)
        .bind(&id)
        .execute(pool)
        .await?;
        if reopened.rows_affected() == 0 {
            continue;
        }
        return Ok(None);
    }
}

async fn recover(pool: &SqlitePool, subject: &str, at: &str) -> Result<Option<Notice>> {
    let rows = sqlx::query(
        "SELECT id, cause, reported_at, ok_streak, flap_count, alerted_at
           FROM outages WHERE subject = ? AND state = 'active' ORDER BY first_seen",
    )
    .bind(subject)
    .fetch_all(pool)
    .await?;
    let mut recovered = Vec::new();
    for row in rows {
        let id: String = row.get("id");
        if row.get::<Option<String>, _>("reported_at").is_none() {
            // A failure that was never reported ends silently.
            sqlx::query(
                "UPDATE outages SET state = 'recovered', last_seen = ?, fail_streak = 0, ok_streak = 0
                  WHERE id = ? AND state = 'active' AND reported_at IS NULL",
            )
            .bind(at)
            .bind(&id)
            .execute(pool)
            .await?;
            continue;
        }
        let streak: i64 = row.get("ok_streak");
        let next = streak + 1;
        if next < RECOVER_OBSERVATIONS {
            sqlx::query("UPDATE outages SET ok_streak = ?, last_seen = ? WHERE id = ? AND state = 'active' AND ok_streak = ?")
                .bind(next)
                .bind(at)
                .bind(&id)
                .bind(streak)
                .execute(pool)
                .await?;
            continue;
        }
        let closed = sqlx::query(
            "UPDATE outages SET state = 'recovered', last_seen = ?, reported_at = ?,
                    last_reported_state = 'recovered', fail_streak = 0, ok_streak = 0
              WHERE id = ? AND state = 'active' AND ok_streak = ?",
        )
        .bind(at)
        .bind(at)
        .bind(&id)
        .bind(streak)
        .execute(pool)
        .await?;
        if closed.rows_affected() == 0 {
            continue;
        }
        let flaps: i64 = row.get("flap_count");
        if flaps == 0 {
            recovered.push(row.get::<String, _>("cause"));
        } else {
            let alerted_at: Option<String> = row.get("alerted_at");
            amend_alert(pool, subject, alerted_at.as_deref(), flaps, false).await;
        }
    }
    if recovered.is_empty() {
        return Ok(None);
    }
    Ok(Some(Notice {
        body: recovered_body(subject, &recovered.join(", ")),
        state: OutageState::Recovered,
    }))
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

        let other = fail_twice(
            &pool,
            subject,
            "2FA 코드 필요",
            "2026-10-28T05:00:00Z",
            "2026-10-28T05:10:00Z",
        )
        .await;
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
        println!("outage row after recovery: {row:?}");
        assert_eq!(
            row,
            (
                "recovered".into(),
                Some("recovered".into()),
                "2026-12-08T00:03:00Z".into()
            )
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

    /// The caller's side of an outage, as schedule.rs announces a cron outage: each notice is
    /// one report under the subject's topic, in the announcement's words.
    #[cfg(feature = "hub-slack")]
    async fn observe_and_post(
        pool: &SqlitePool,
        owner: &str,
        subject: &str,
        failing: bool,
        now: DateTime<Utc>,
    ) {
        let notice = observe(pool, subject, "disk full", failing, now)
            .await
            .expect("observe");
        if let Some(notice) = notice {
            let text = match notice.state {
                OutageState::Active => crate::locale::text(
                    &format!("[크론 {subject}] 실행이 실패했습니다. 오류: disk full"),
                    &format!("[cron {subject}] failed. Error: disk full"),
                ),
                OutageState::Recovered => crate::locale::text(
                    &format!("[크론 {subject}] 다시 정상적으로 실행됐습니다."),
                    &format!("[cron {subject}] runs normally again."),
                ),
            };
            let report = crate::report_gate::Report::new(
                Uuid::new_v4().to_string(),
                "cron",
                alert_topic(subject),
                crate::report_gate::Salience::Action,
                text,
            )
            .with_state(notice.state.as_str());
            crate::owner_alert::notify_report(pool, owner, &report)
                .await
                .expect("post");
        }
    }

    #[cfg(feature = "hub-slack")]
    fn calls_named(
        calls: &crate::chat::slack_web::mock::Calls,
        method: &str,
    ) -> Vec<serde_json::Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body.clone())
            .collect()
    }

    /// QA happy path: a real outage that fails on every run for hours is one alert, and its
    /// recovery one more post.
    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn qa_happy_one_alert_per_real_outage() {
        let (base, calls) = crate::chat::slack_web::mock::serve("B1").await;
        let pool = crate::storage::memory().await.unwrap();
        let owner = crate::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "UOWNER",
            None::<String>,
            "UOWNER",
        )
        .storage_key();
        let start = Utc::now();
        crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            for minute in 0..30 {
                observe_and_post(
                    &pool,
                    &owner,
                    "nightly",
                    true,
                    start + Duration::minutes(minute * 10),
                )
                .await;
            }
            observe_and_post(
                &pool,
                &owner,
                "nightly",
                false,
                start + Duration::minutes(300),
            )
            .await;
            observe_and_post(
                &pool,
                &owner,
                "nightly",
                false,
                start + Duration::minutes(310),
            )
            .await;
        })
        .await;
        let posts = calls_named(&calls, "chat.postMessage");
        println!("QA happy: chat.postMessage bodies captured by the mock Slack: {posts:?}");
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert!(
            posts[0]["text"]
                .as_str()
                .unwrap()
                .contains("실행이 실패했습니다"),
            "{posts:?}"
        );
        assert!(
            posts[1]["text"]
                .as_str()
                .unwrap()
                .contains("다시 정상적으로 실행됐습니다"),
            "{posts:?}"
        );
        for post in &posts {
            let text = post["text"].as_str().unwrap();
            assert!(
                !text.contains("failed. Error") && !text.contains("runs normally again"),
                "one language: {text}"
            );
        }
        assert!(calls_named(&calls, "chat.update").is_empty());
    }

    /// QA failure path: the 12-08 disk-full flapping. Three fail -> recover -> fail cycles in
    /// one hour are one alert and its one recovery line; every later relapse and recovery only
    /// edits the original alert with the flap count. Past the window a relapse is new again.
    #[cfg(feature = "hub-slack")]
    #[tokio::test]
    async fn qa_failure_flapping_three_cycles_in_an_hour_is_one_alert_and_edits() {
        let (base, calls) = crate::chat::slack_web::mock::serve("B1").await;
        let pool = crate::storage::memory().await.unwrap();
        let owner = crate::chat::session::SessionKey::new(
            "slack",
            None::<String>,
            "UOWNER",
            None::<String>,
            "UOWNER",
        )
        .storage_key();
        // Observed in the past, so the alert's outbox row (stamped with the real clock) is no
        // older than the alert it carries.
        let start = Utc::now() - Duration::minutes(40);
        let minute = |n: i64| start + Duration::minutes(n);
        crate::chat::slack::with_test_api(base, "xoxb-test".into(), async {
            // Cycle 1: confirmed failure, confirmed recovery.
            for (n, failing) in [(0, true), (2, true), (4, false), (6, false)] {
                observe_and_post(&pool, &owner, "disk", failing, minute(n)).await;
            }
            // Cycles 2 and 3 within the hour.
            for (n, failing) in [
                (10, true),
                (12, false),
                (14, false),
                (20, true),
                (22, false),
                (24, false),
                (30, true),
            ] {
                observe_and_post(&pool, &owner, "disk", failing, minute(n)).await;
            }
        })
        .await;
        let posts = calls_named(&calls, "chat.postMessage");
        let edits = calls_named(&calls, "chat.update");
        println!("QA failure: chat.postMessage bodies captured by the mock Slack: {posts:?}");
        println!("QA failure: chat.update bodies captured by the mock Slack: {edits:?}");
        assert_eq!(
            posts.len(),
            2,
            "one alert and its one recovery line: {posts:?}"
        );
        assert!(
            posts[0]["text"]
                .as_str()
                .unwrap()
                .contains("실행이 실패했습니다"),
            "{posts:?}"
        );
        assert!(
            posts[1]["text"]
                .as_str()
                .unwrap()
                .contains("다시 정상적으로 실행됐습니다"),
            "{posts:?}"
        );
        assert_eq!(
            edits.len(),
            5,
            "relapse, recovery, relapse, recovery, relapse: {edits:?}"
        );
        let alert_ts: String =
            sqlx::query_scalar("SELECT posted_ts FROM chat_outbox ORDER BY id LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            edits.iter().all(|edit| edit["ts"] == alert_ts.as_str()),
            "only the original alert is edited"
        );
        let last = edits.last().unwrap()["text"].as_str().unwrap();
        assert!(
            last.starts_with(posts[0]["text"].as_str().unwrap()),
            "{last}"
        );
        assert_eq!(
            last.matches(FLAP_MARKER).count(),
            1,
            "the flap line is replaced, not repeated: {last}"
        );
        assert!(last.contains("3번 반복됐습니다"), "{last}");
        assert!(last.contains("지금 다시 실패하고 있습니다"), "{last}");
        let flaps: i64 =
            sqlx::query_scalar("SELECT flap_count FROM outages WHERE subject = 'disk'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(flaps, 3);
    }
}
