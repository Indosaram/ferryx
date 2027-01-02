use ferryx_hub_engine::lanes::pause::*;
use ferryx_hub_engine::lanes::state::{insert_lane, transition, LaneStatus};
use ferryx_hub_work::testkit;
use sqlx::SqlitePool;

async fn lane_status(pool: &SqlitePool, key: &str) -> String {
    sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_paused_goal_lane_shows_blocked_and_resumes() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let rt = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    let goal = testkit::admit(&pool, "ledger").await.unwrap().goal_id;
    testkit::show(&pool, &goal, "running").await.unwrap();
    let key: String = sqlx::query_scalar("SELECT lane_key FROM supervisor_goals WHERE goal_id = ?")
        .bind(&goal)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(pause(&pool, &rt, &key, "session:lead").await.unwrap());
    assert!(!pause(&pool, &rt, &key, "session:lead").await.unwrap());
    assert!(is_paused(&pool, &key).await.unwrap());
    assert!(paused_keys(&pool).await.unwrap().contains(&key));
    assert_eq!(lane_status(&pool, &key).await, "blocked");
    assert!(resume(&pool, &rt, &key).await.unwrap());
    assert!(!resume(&pool, &rt, &key).await.unwrap());
    assert_eq!(lane_status(&pool, &key).await, "working");
    assert!(pause(&pool, &rt, "nope", "x").await.is_err());

    sqlx::query("UPDATE lanes SET status = 'closed' WHERE key = ?")
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    assert!(pause(&pool, &rt, &key, "x").await.is_err());
    let reasons: Vec<Option<String>> =
        sqlx::query_scalar("SELECT reason FROM lane_history WHERE lane_key = ? ORDER BY id")
            .bind(&key)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(reasons.contains(&Some("paused".into())));
    assert!(reasons.contains(&Some("resumed".into())));
}

#[tokio::test]
async fn a_lane_without_a_goal_is_history_to_pause_and_resume() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let rt = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
    insert_lane(&pool, "ledger", "Ledger", "lead", "/tmp", "file marker")
        .await
        .unwrap();
    transition(&pool, "ledger", LaneStatus::Working, Some("launched"))
        .await
        .unwrap();
    let refused = pause(&pool, &rt, "ledger", "session:lead")
        .await
        .unwrap_err();
    assert_eq!(
        refused.code(),
        Some(ferryx_hub_engine::lanes::runner::LEGACY_LANE_HISTORICAL),
        "{refused:?}"
    );
    assert!(!resume(&pool, &rt, "ledger").await.unwrap());
    assert!(!is_paused(&pool, "ledger").await.unwrap());
    assert_eq!(lane_status(&pool, "ledger").await, "working");
}
