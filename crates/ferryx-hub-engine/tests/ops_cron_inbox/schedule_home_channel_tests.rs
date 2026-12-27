use ferryx_hub_engine::schedule::*;
use ferryx_hub_engine::chat::adapter::{adapter_for, adapters, imported_home};
use ferryx_hub_engine::storage::WriteTx;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use sqlx::SqlitePool;
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::storage::now_rfc3339;

#[test]
fn leases_retries_and_slack_threads_follow_the_gateway() {
    assert!(!should_reclaim(
        Some(4),
        false,
        TimeDelta::minutes(1),
        |_| true
    ));
    assert!(should_reclaim(Some(4), true, TimeDelta::minutes(1), |_| {
        false
    }));
    assert!(!should_reclaim(
        Some(4),
        true,
        TimeDelta::minutes(1),
        |_| true
    ));
    assert!(should_reclaim(None, true, TimeDelta::minutes(1), |_| true));
    assert!(should_reclaim(
        Some(4),
        true,
        TimeDelta::minutes(121),
        |_| true
    ));
    assert_eq!(failure_backoff(1), Duration::from_secs(10));
    assert_eq!(failure_backoff(2), Duration::from_secs(20));
    assert_eq!(failure_backoff(20), Duration::from_secs(3600));
    let targets = delivery_targets(
        &serde_json::json!({"deliver": "slack:C0WORK:1700.0001, discord:42, local"}),
    );
    assert_eq!(targets[0].platform, "slack");
    assert_eq!(targets[0].thread_id.as_deref(), Some("1700.0001"));
    assert_eq!(
        targets[1],
        Delivery {
            platform: "discord".into(),
            chat_id: "42".into(),
            thread_id: None
        }
    );
    let (_, delivery) = map_payload(r#"{"deliver":"slack:C1"}"#).unwrap();
    assert!(delivery.contains("C1"));
    assert_eq!(
        incident_kind("failed", Some("lease expired before completion"), false)
            .unwrap()
            .0,
        "stuck"
    );
    assert_eq!(
        incident_kind(
            "failed",
            Some("LOGIN_REQUIRED: google accountchooser"),
            false
        )
        .unwrap()
        .0,
        "auth_required"
    );
    assert_eq!(
        incident_kind("failed", Some("PASSKEY_REQUIRED"), false)
            .unwrap()
            .0,
        "auth_required"
    );
    assert!(remediation_due(3, false));
    assert!(!remediation_due(3, true));
    assert_eq!(parse_run_now(r#"{"id":"job-1"}"#).unwrap(), "job-1");
}

#[tokio::test]
async fn a_due_job_delivers_and_the_third_failure_opens_a_lane() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('daily','every 10m',?,1,?, '[]')")
        .bind(r#"{"command":"printf hi","deliver":"slack:C1:1700.1"}"#)
        .bind(&due)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('quiet','every 10m',?,1,?, '[]')")
        .bind(r#"{"command":"printf '[SILENT]'","deliver":"slack:C1"}"#)
        .bind(&due)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json, consecutive_failures) VALUES('broken','every 10m',?,1,?, '[]', 2)")
        .bind(r#"{"command":"exit 1","deliver":"slack:C9"}"#)
        .bind(&due)
        .execute(&pool)
        .await
        .unwrap();
    let deliveries = drive_due(&pool, Utc::now()).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].job_id, "daily");
    assert_eq!(deliveries[0].text, "hi");
    assert_eq!(deliveries[0].targets[0].chat_id, "C1");
    assert_eq!(
        deliveries[0].targets[0].thread_id.as_deref(),
        Some("1700.1")
    );
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM cron_problems WHERE job_id = 'broken'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kind, "failed");
    // The remediator (cron_remediate) triages the queued problem; the scheduler opens
    // no lane on its own any more.
    let (state, lane): (String, Option<String>) =
        sqlx::query_as("SELECT status, lane_key FROM cron_problems WHERE job_id = 'broken'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((state.as_str(), lane), ("open", None));
    let event: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = 'cron_problem'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(event, 1);
    remember_delivery(
        &pool,
        "daily",
        Some("unconfigured delivery transport: slack"),
    )
    .await
    .unwrap();
    let stored: String =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = 'daily'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(stored.contains("unconfigured delivery transport: slack"));
    let wait = next_wait(&pool, Utc::now()).await.unwrap();
    assert!(wait > Duration::ZERO);
}

#[tokio::test]
async fn a_due_originless_job_targets_the_imported_home_channel() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'C0HOME')")
        .execute(&pool)
        .await
        .unwrap();
    let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('home','every 10m',?,1,?, '[]')")
        .bind(r#"{"command":"printf hi","deliver":"origin"}"#)
        .bind(&due)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('local','every 10m',?,1,?, '[]')")
        .bind(r#"{"command":"printf hi","deliver":"local"}"#)
        .bind(&due)
        .execute(&pool)
        .await
        .unwrap();
    let deliveries = drive_due(&pool, Utc::now()).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].job_id, "home");
    assert_eq!(deliveries[0].targets[0].platform, "slack");
    assert_eq!(deliveries[0].targets[0].chat_id, "C0HOME");
}

#[tokio::test]
async fn a_new_cron_failure_is_logged_and_posted_only_to_a_stored_home_channel() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures) VALUES('broken','every 1m','{}',1,3)")
        .execute(&pool)
        .await
        .unwrap();
    // A failure is announced once it held for two runs.
    for run in ["run-1", "run-2"] {
        note_run_health(
            &pool,
            "broken",
            run,
            "failed",
            "",
            Some("disk full"),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
    }
    let logged: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM hub_log WHERE message LIKE '[크론 broken]%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(logged, 1);
    let message: String = sqlx::query_scalar("SELECT message FROM hub_log")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        message.starts_with("[크론 broken] 실행이 실패했습니다. 오류: disk full"),
        "{message}"
    );
    let outbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(outbox, 0);
    note_run_health(
        &pool,
        "broken",
        "run-2",
        "failed",
        "",
        Some("disk full"),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let logged: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM hub_log WHERE message LIKE '[크론 broken]%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(logged, 1, "a duplicate problem is not announced again");
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'CHOME')")
        .execute(&pool)
        .await
        .unwrap();
    for run in ["run-3", "run-4"] {
        note_run_health(
            &pool,
            "broken",
            run,
            "failed",
            "",
            Some("socket refused"),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
    }
    let queued: Vec<(String, String)> =
        sqlx::query_as("SELECT session_key, text FROM chat_outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(queued[0].1.contains("오류: socket refused"), "{queued:?}");
    let session = ferryx_hub_engine::chat::session::SessionKey::from_storage_key(&queued[0].0).unwrap();
    assert_eq!(session.channel_id, "CHOME");
}

/// A failing job is one outage: one notice once it failed two runs in a row, nothing while
/// the same cause repeats on new runs, one notice when two clean runs recover it, and nothing
/// after that. A relapse past the flap window is a new outage, confirmed the same way.
#[tokio::test]
async fn a_repeating_cron_failure_is_reported_once_and_its_recovery_once() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures) VALUES('collect','every 1m','{}',1,3)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'CHOME')")
        .execute(&pool)
        .await
        .unwrap();
    let fail = |run: &'static str| {
        let pool = pool.clone();
        async move {
            note_run_health(
                &pool,
                "collect",
                run,
                "failed",
                "",
                Some("LOGIN_FAILED Error: CDP command timeout: Page.navigate"),
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }
    };
    let posted = |pool: SqlitePool| async move {
        sqlx::query_scalar::<_, String>("SELECT text FROM chat_outbox ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    fail("run-1").await;
    // The problem row is fixed by a later clean run in production; here the same cause
    // keeps failing on new runs: the second run confirms the outage, the third posts nothing.
    sqlx::query("UPDATE cron_problems SET status = 'fixed'")
        .execute(&pool)
        .await
        .unwrap();
    fail("run-2").await;
    fail("run-3").await;
    assert_eq!(
        posted(pool.clone()).await.len(),
        1,
        "{:?}",
        posted(pool.clone()).await
    );
    let succeed = |run: &'static str| {
        let pool = pool.clone();
        async move {
            note_run_health(
                &pool,
                "collect",
                run,
                "succeeded",
                "ok",
                None,
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }
    };
    succeed("run-4").await;
    succeed("run-5").await;
    let texts = posted(pool.clone()).await;
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts[1].contains("다시 정상적으로 실행됐습니다"),
        "{texts:?}"
    );
    // The flap window has passed since the recovery was reported.
    sqlx::query(
        "UPDATE outages SET reported_at = '2000-01-01T00:00:00Z' WHERE subject = 'collect'",
    )
    .execute(&pool)
    .await
    .unwrap();
    fail("run-6").await;
    fail("run-7").await;
    assert_eq!(
        posted(pool.clone()).await.len(),
        3,
        "a recovered job that fails again is new"
    );
}
