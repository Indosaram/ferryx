use chrono::{DateTime, Duration, SecondsFormat, Utc};
use ferryx_hub_engine::error::Result;
use ferryx_hub_engine::outages::*;
use ferryx_hub_engine::storage::WriteTx;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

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
            OutageState::Active => ferryx_hub_engine::locale::text(
                &format!("[크론 {subject}] 실행이 실패했습니다. 오류: disk full"),
                &format!("[cron {subject}] failed. Error: disk full"),
            ),
            OutageState::Recovered => ferryx_hub_engine::locale::text(
                &format!("[크론 {subject}] 다시 정상적으로 실행됐습니다."),
                &format!("[cron {subject}] runs normally again."),
            ),
        };
        let report = ferryx_hub_engine::report_gate::Report::new(
            Uuid::new_v4().to_string(),
            "cron",
            alert_topic(subject),
            ferryx_hub_engine::report_gate::Salience::Action,
            text,
        )
        .with_state(notice.state.as_str());
        ferryx_hub_engine::owner_alert::notify_report(pool, owner, &report)
            .await
            .expect("post");
    }
}

#[cfg(feature = "hub-slack")]
fn calls_named(
    calls: &ferryx_hub_engine::chat::slack_web::mock::Calls,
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
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let owner = ferryx_hub_engine::chat::session::SessionKey::new(
        "slack",
        None::<String>,
        "UOWNER",
        None::<String>,
        "UOWNER",
    )
    .storage_key();
    let start = Utc::now();
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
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
    eprintln!("QA happy: chat.postMessage bodies captured by the mock Slack: {posts:?}");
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
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let owner = ferryx_hub_engine::chat::session::SessionKey::new(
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
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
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
    eprintln!("QA failure: chat.postMessage bodies captured by the mock Slack: {posts:?}");
    eprintln!("QA failure: chat.update bodies captured by the mock Slack: {edits:?}");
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
    let flaps: i64 = sqlx::query_scalar("SELECT flap_count FROM outages WHERE subject = 'disk'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(flaps, 3);
}
