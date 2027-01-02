use ferryx_hub_engine::lanes::actions::*;

#[tokio::test]
async fn an_open_legacy_file_only_lane_is_blocked_at_start() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    ferryx_hub_engine::lanes::state::insert_lane(
        &pool,
        "old-file",
        "Old",
        "lead",
        "/tmp",
        "file marker",
    )
    .await
    .unwrap();
    assert_eq!(migrate_legacy_file_only_lanes(&pool).await.unwrap(), 1);
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'old-file'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "blocked");
    let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE lane_key = 'old-file' AND kind = 'legacy_file_only_done_check'").fetch_one(&pool).await.unwrap();
    assert_eq!(notices, 1);
    assert_eq!(migrate_legacy_file_only_lanes(&pool).await.unwrap(), 1);
    let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE lane_key = 'old-file' AND kind = 'legacy_file_only_done_check'").fetch_one(&pool).await.unwrap();
    assert_eq!(notices, 1);
}

#[tokio::test]
async fn a_cron_fix_lane_keeps_its_rerun_settlement() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    ferryx_hub_engine::lanes::state::insert_lane(
        &pool,
        "cron-fix-task",
        "Cron fix",
        "lead",
        "/tmp",
        "file marker",
    )
    .await
    .unwrap();
    let stored: String =
        sqlx::query_scalar("SELECT done_signals FROM lanes WHERE key = 'cron-fix-task'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(stored.contains("file marker"));
    assert!(
        ferryx_hub_engine::cron_remediate::settle_lane(&pool, "cron-fix-task")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_tracker_never_moves_a_lane_without_a_goal_back_to_work() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    ferryx_hub_engine::lanes::state::insert_lane(&pool, "old", "Old", "lead", "/tmp", "done")
        .await
        .unwrap();
    sqlx::query("UPDATE lanes SET status = 'closed' WHERE key = 'old'")
        .execute(&pool)
        .await
        .unwrap();
    for action in ["send", "reopen"] {
        let refused = apply_lane_action(&pool, "old", action, "go on", false)
            .await
            .unwrap_err();
        assert!(refused.starts_with("LEGACY_LANE_HISTORICAL:"), "{refused}");
    }
    let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'old'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "closed");
}
