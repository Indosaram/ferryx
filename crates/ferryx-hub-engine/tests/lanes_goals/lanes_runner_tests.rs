use ferryx_hub_engine::lanes::runner::legacy_history;
use ferryx_hub_engine::lanes::state;

#[tokio::test]
async fn lanes_under_a_legacy_goal_are_history() {
    use ferryx_hub_engine::goals::contract::{set_contract, RequirementSpec};
    use ferryx_hub_engine::goals::types::GoalMode;
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for key in ["lane-goal", "lane-cron"] {
        state::insert_lane(&pool, key, "work", "lead", "/repo", "merged acme/app#1")
            .await
            .unwrap();
    }
    set_contract(
        &pool,
        "lane-goal",
        &[RequirementSpec {
            id: "r1".into(),
            text: "ship".into(),
            verifier: "cargo test".into(),
        }],
        GoalMode::Supervised,
        5,
    )
    .await
    .unwrap();
    assert!(legacy_history(&pool, "lane-goal").await.unwrap());
    assert!(!legacy_history(&pool, "lane-cron").await.unwrap());
}

/// The device's lanes carry no legacy goal: a lane of legacy origin (it existed when the
/// startup conversion marked the history) is history, while a lane created after the conversion
/// is not.
#[tokio::test]
async fn a_legacy_origin_lane_without_a_goal_is_history_and_a_later_lane_is_not() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    state::insert_lane(
        &pool,
        "lane-old",
        "work",
        "lead",
        "/repo",
        "merged acme/app#1",
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT OR IGNORE INTO supervisor_legacy_history(id, source, detected_at) VALUES(1, 'upgrade', ?)",
    )
    .bind(ferryx_hub_core::storage::now_rfc3339())
    .execute(&pool)
    .await
    .unwrap();
    ferryx_hub_engine::supervisor::cutover::convert_at_startup(
        &pool,
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    state::insert_lane(
        &pool,
        "lane-new",
        "work",
        "lead",
        "/repo",
        "merged acme/app#1",
    )
    .await
    .unwrap();
    assert!(legacy_history(&pool, "lane-old").await.unwrap());
    assert!(!legacy_history(&pool, "lane-new").await.unwrap());
}
