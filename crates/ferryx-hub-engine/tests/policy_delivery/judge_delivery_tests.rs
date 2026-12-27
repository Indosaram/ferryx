use chrono::{DateTime, NaiveDate, Utc};
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::judge::*;
use ferryx_hub_engine::running_bot::BotSlot;
use ferryx_hub_engine::storage::now_rfc3339;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn script(body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fx-jev-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (name, contents) = if cfg!(windows) {
        ("typesafe-judge.cmd", format!("@echo off\r\n{body}\r\n"))
    } else {
        ("typesafe-judge", format!("#!/bin/sh\n{body}\n"))
    };
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

async fn calls(pool: &SqlitePool) -> Vec<(String, String, i64)> {
    sqlx::query_as("SELECT purpose, outcome, used_fallback FROM judge_calls ORDER BY rowid")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn owner_budget_alert_day(pool: &SqlitePool) -> Option<String> {
    sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(OWNER_BUDGET_ALERT_KEY)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_spent_owner_triage_budget_alerts_the_owner_once_a_day() {
    assert!(
        ferryx_hub_engine::chat::slack::bot_token().is_none(),
        "refusing to post a budget alert while a Slack token is configured"
    );
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'C0HOME')")
        .execute(&pool)
        .await
        .unwrap();
    let judge = Judge::bare()
        .with_pool(pool.clone())
        .with_bin(script("echo hold"))
        .with_budget_caps(2, 5);
    let inbox = ["owner_must_act", "unclassified", "hold"];
    for _ in 0..2 {
        assert_eq!(
            judge
                .choice(Purpose::InboxClass, "mail", "i", &inbox)
                .await
                .unwrap(),
            Choice::new("hold")
        );
    }
    assert!(
        notices(&pool).await.is_empty(),
        "no alert before the budget is spent"
    );
    for _ in 0..3 {
        assert_eq!(
            judge
                .choice(Purpose::InboxClass, "mail", "i", &inbox)
                .await
                .unwrap(),
            Choice::capped("unclassified")
        );
    }
    assert_eq!(
        judge
            .choice(Purpose::OwnerIntent, "dm", "i", &["wake", "hold"])
            .await
            .unwrap(),
        Choice::capped("wake")
    );
    // A restarted hub (a new judge on the same database) stays silent the same day.
    let restarted = Judge::bare().with_pool(pool.clone()).with_budget_caps(2, 5);
    assert!(restarted.jev_cap_reached(Purpose::InboxClass).await);
    let alerts = notices(&pool).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains(OWNER_JUDGE_DAILY_KEY), "{}", alerts[0]);
    assert!(alerts[0].contains('2'), "{}", alerts[0]);
    let session: String = sqlx::query_scalar("SELECT session_key FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(session.contains("C0HOME"), "{session}");
    assert_eq!(
        owner_budget_alert_day(&pool).await,
        Some(owner_today().to_string())
    );
    // Internal checks keep their own budget meanwhile.
    assert_eq!(
        judge
            .choice(Purpose::Commitment, "s", "i", &["none", "hold"])
            .await
            .unwrap(),
        Choice::new("hold")
    );
    // A lost hub_meta claim is still one post: the gate withholds the identical notice.
    sqlx::query("DELETE FROM hub_meta WHERE key = ?")
        .bind(OWNER_BUDGET_ALERT_KEY)
        .execute(&pool)
        .await
        .unwrap();
    assert!(restarted.jev_cap_reached(Purpose::InboxClass).await);
    assert_eq!(
        owner_budget_alert_day(&pool).await,
        Some(owner_today().to_string())
    );
    assert_eq!(notices(&pool).await.len(), 1);
}

/// Seeds `judge_calls` rows for `purpose` in the order they were made: `failed`, then `ok`.
async fn seed_calls(pool: &SqlitePool, purpose: &str, failed: usize, ok: usize) {
    let outcomes = std::iter::repeat_n("failed", failed).chain(std::iter::repeat_n("ok", ok));
    for outcome in outcomes {
        sqlx::query(
            "INSERT INTO judge_calls(id, purpose, kind, ms, outcome, used_fallback, created_at) VALUES(?, ?, 'choice', 1, ?, 0, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(purpose)
        .bind(outcome)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn notices(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A judge whose model call appends one line to `ran`, so a test can prove that a held call
/// never reached the binary.
fn counting_judge(pool: &SqlitePool, ran: &Path) -> Judge {
    Judge::bare()
        .with_pool(pool.clone())
        .with_bin(script(&format!("echo 1 >> {}; echo hold", ran.display())))
        .with_caps(1000, 1000)
}

#[tokio::test]
async fn a_purpose_breaker_trips_at_half_failed_calls_and_skips_the_model() {
    assert_eq!(PURPOSE_BREAKER_OPEN, Duration::from_secs(3600));
    assert_eq!(PURPOSE_BREAKER_WINDOW, 50);
    assert_eq!(PURPOSE_BREAKER_RATE, 0.5);
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let ran = std::env::temp_dir().join(format!("fx-pb-{}", uuid::Uuid::new_v4()));
    let judge = counting_judge(&pool, &ran);
    // 52% of the calls in the window already failed: this call completes the fiftieth, so it
    // is the one that trips the breaker for the next hour.
    seed_calls(&pool, "inbox_class", 26, 23).await;
    let options = ["owner_must_act", "hold"];
    assert_eq!(
        judge
            .choice(Purpose::InboxClass, "s", "i", &options)
            .await
            .unwrap(),
        Choice::new("hold")
    );
    assert_eq!(std::fs::read_to_string(&ran).unwrap().lines().count(), 1);
    let states = purpose_breaker_states(&pool).await.unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].purpose, "inbox_class");
    assert!(states[0].closed_at.is_none());
    assert!(states[0].trip_notice_at.is_some());
    assert!(
        states[0].trip_baseline.contains("broken="),
        "{}",
        states[0].trip_baseline
    );
    // The trip is logged, never queued to the owner chat; `hub status` lists it instead.
    assert!(
        notices(&pool).await.is_empty(),
        "a breaker trip queues no chat_outbox row"
    );
    let status = ferryx_hub_engine::control::status_report(
        &pool,
        &ferryx_hub_engine::control::LiveHub::default(),
    )
    .await;
    assert_eq!(
        status["judgeBreakers"].as_array().map(Vec::len),
        Some(1),
        "{status}"
    );
    assert_eq!(status["judgeBreakers"][0]["purpose"], "inbox_class");
    assert_eq!(
        status["judgeBreakers"][0]["openedAt"].as_str(),
        Some(states[0].opened_at.as_str())
    );
    assert_eq!(
        status["judgeBreakers"][0]["openUntil"].as_str(),
        Some(states[0].open_until.as_str())
    );

    // While open the purpose answers conservatively and never reaches the binary.
    assert_eq!(
        judge
            .choice(Purpose::InboxClass, "s", "i", &options)
            .await
            .unwrap(),
        Choice::capped("owner_must_act")
    );
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap().lines().count(),
        1,
        "a held call sends nothing to the model"
    );
    let rows = calls(&pool).await;
    assert!(
        rows.iter()
            .any(|(_, outcome, _)| outcome == "breaker_open:owner_must_act"),
        "{rows:?}"
    );
    // Another semantic purpose keeps calling its model.
    assert_eq!(
        judge
            .choice(Purpose::Commitment, "s", "i", &["none", "hold"])
            .await
            .unwrap(),
        Choice::new("hold")
    );
}
