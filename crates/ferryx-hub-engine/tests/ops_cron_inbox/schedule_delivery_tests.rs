use chrono::{DateTime, TimeDelta, Utc};
use ferryx_hub_engine::chat::adapter::{adapter_for, adapters, imported_home};
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::schedule::*;
use ferryx_hub_engine::storage::now_rfc3339;
use ferryx_hub_engine::storage::WriteTx;
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

#[tokio::test]
async fn a_due_job_is_claimed_once_and_a_failure_opens_an_incident() {
    // This failure ("[크론 job] ... 오류: boom") once reached the owner's live Slack channel
    // through the hub env file. Any post it makes now lands on the mock Slack instead.
    #[cfg(feature = "hub-slack")]
    {
        let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve("B1").await;
        ferryx_hub_engine::chat::slack::with_test_api(
            base,
            "xoxb-test".into(),
            a_due_job_failure_opens_an_incident(),
        )
        .await;
        let calls = calls.lock().unwrap().clone();
        eprintln!("mock slack captured after the boom failure: {calls:?}");
        assert!(
            calls.is_empty(),
            "no stored home channel, so nothing is posted: {calls:?}"
        );
    }
    #[cfg(not(feature = "hub-slack"))]
    a_due_job_failure_opens_an_incident().await;
}

async fn a_due_job_failure_opens_an_incident() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    let due = (Utc::now() - TimeDelta::minutes(1)).to_rfc3339();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json) VALUES('job','every 10m','{\"deliver\":\"slack:C1\"}',1,?, '[]')")
        .bind(&due)
        .execute(&pool)
        .await
        .unwrap();
    let pid = std::process::id();
    let claimed = claim_due(&pool, Utc::now(), pid).await.unwrap();
    assert_eq!(
        claimed
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>(),
        vec!["job"]
    );
    let occurrence = claimed[0].occurrence.clone();
    assert_eq!(occurrence.as_deref(), Some(due.as_str()));
    assert!(claim_due(&pool, Utc::now(), pid).await.unwrap().is_empty());
    finish_run(
        &pool,
        "job",
        &claimed[0].run_id,
        false,
        Some("boom"),
        "",
        occurrence.as_deref(),
    )
    .await
    .unwrap();
    let incidents: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM cron_incidents WHERE job_id = 'job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(incidents, 1);
    // As omo's needs_owner: the failure becomes an owner item the alert sweep posts.
    let alerts = ferryx_hub_engine::owner_alert::pending_alerts(&pool, Utc::now())
        .await
        .unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].item_id, cron_owner_item_id("job"));
    assert_eq!(
        ferryx_hub_engine::owner_alert::alert_line(&alerts[0]),
        "📬 [크론] job — job: 확인 필요 - failed: boom"
    );
    let failures: i64 =
        sqlx::query_scalar("SELECT consecutive_failures FROM scheduled_jobs WHERE id = 'job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failures, 1);
    let payload: String =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = 'job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["last_status"], "failed");
    assert_eq!(payload["last_error"], "boom");
    assert!(payload["last_delivery_error"].is_null());
    assert_eq!(payload["last_occurrence"], due);
    assert_eq!(payload["repeat"]["completed"], 1);
    assert!(payload["retry_at"].as_str().is_some());
}

#[tokio::test]
async fn run_now_posts_an_originless_job_to_the_imported_home_channel() {
    assert!(
        ferryx_hub_engine::chat::slack::bot_token().is_none(),
        "refusing to post a run-now delivery while a Slack token is configured"
    );
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'C0HOME')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('job-1','every 1m',?,1)")
        .bind(r#"{"command":"printf 확인해주세요","deliver":"origin","report_salience":"action"}"#)
        .execute(&pool)
        .await
        .unwrap();
    let receipt = run_native_job(&pool, "job-1", false, false, STARTED_BY_RUN_NOW)
        .await
        .unwrap();
    assert_eq!(receipt.status, "succeeded");
    assert_eq!(receipt.output.as_deref(), Some("확인해주세요"));
    assert_eq!(
        receipt.last_delivery_error.as_deref(),
        Some("Slack delivery has no receipt yet; queued for retry")
    );
    let stored: String =
        sqlx::query_scalar("SELECT payload_json FROM scheduled_jobs WHERE id = 'job-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(stored.contains("Slack delivery has no receipt yet; queued for retry"));
}
