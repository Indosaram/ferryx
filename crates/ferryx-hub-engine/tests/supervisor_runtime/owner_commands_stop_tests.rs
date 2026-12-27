use chrono::Utc;
use ferryx_hub_engine::agent_control::{AgentControl, AgentOp, LOCAL_HOST_ID};
use ferryx_hub_engine::error::{HubError, Result};
use ferryx_hub_engine::running_bot::BotSlot;
use ferryx_hub_engine::storage::now_rfc3339;
use ferryx_hub_engine::supervisor::autonomy_rules::{self, Action, Decision};
use ferryx_hub_engine::supervisor::delivery_report;
use ferryx_hub_engine::supervisor::goal_delivery::{self, Mode};
use ferryx_hub_engine::supervisor::orchestration::AgentHost;
use ferryx_hub_engine::supervisor::owner_commands::*;
use ferryx_hub_engine::supervisor::run_queue::{RunQueue, RUN_UNCONFIRMED};
use ferryx_hub_engine::supervisor::usage_limits::{self, Scope};
use ferryx_hub_engine::supervisor::{RunState, SupervisorRuntime};
use sqlx::SqlitePool;
use std::sync::Arc;

#[tokio::test]
async fn stop_blocks_starts_and_stops_running_runs_until_resume() {
    let pool = ferryx_hub_engine::storage::memory().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&pool)
        .await
        .unwrap();
    for (run, state) in [("r1", "running"), ("r2", "queued")] {
        sqlx::query(
            "INSERT INTO supervisor_goal_runs(run_id, goal_id, attempt, harness_id, state, created_at)
             VALUES(?, ?, 1, 'h', ?, 'now')",
        )
        .bind(run)
        .bind(run)
        .bind(state)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, delivery_json)
         VALUES('job', 'every 10m', '{}', 1, '2020-01-01T00:00:00Z', '[]')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let _turn = ferryx_hub_engine::chat::turns::begin("turn-under-way", "C1");
    let cancelled = ferryx_hub_engine::chat::turns::cancelled("turn-under-way").unwrap();
    assert!(handle(&pool, "resume").await.is_none());
    assert!(handle(&pool, "stop everything").await.is_some());
    assert!(is_stopped(&pool).await.unwrap());
    assert!(stopped_notice(&pool).await.is_some());
    assert!(usage_limits::may_start(&pool, "r2")
        .await
        .unwrap()
        .is_some());
    assert!(*cancelled.borrow());
    assert!(ferryx_hub_engine::control_state::is_paused(&pool)
        .await
        .unwrap());
    let now = chrono::Utc::now();
    assert!(ferryx_hub_engine::schedule::claim_due(&pool, now, 1)
        .await
        .unwrap()
        .is_empty());
    assert!(!ferryx_hub_engine::schedule::next_wait(&pool, now)
        .await
        .unwrap()
        .is_zero());
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM supervisor_goal_runs ORDER BY run_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(states, ["stopped", "queued"]);
    assert!(handle(&pool, "resume").await.is_some());
    assert!(!is_stopped(&pool).await.unwrap());
    assert!(stopped_notice(&pool).await.is_none());
    assert_eq!(usage_limits::may_start(&pool, "r2").await.unwrap(), None);
    assert!(!ferryx_hub_engine::control_state::is_paused(&pool)
        .await
        .unwrap());
    assert_eq!(
        ferryx_hub_engine::schedule::claim_due(&pool, chrono::Utc::now(), 1)
            .await
            .unwrap()
            .len(),
        1
    );
}
