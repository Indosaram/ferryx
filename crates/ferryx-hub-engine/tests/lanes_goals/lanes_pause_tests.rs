    use ferryx_hub_engine::lanes::pause::*;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::lanes::state::{insert_lane, transition, LaneStatus};

    #[tokio::test]
    async fn a_paused_lane_keeps_its_status_and_reopen_keeps_the_hold() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let rt = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
        insert_lane(&pool, "ledger", "Ledger", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        transition(&pool, "ledger", LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        assert!(pause(&pool, &rt, "ledger", "session:lead").await.unwrap());
        assert!(!pause(&pool, &rt, "ledger", "session:lead").await.unwrap());
        assert!(is_paused(&pool, "ledger").await.unwrap());
        assert!(paused_keys(&pool).await.unwrap().contains("ledger"));
        let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'ledger'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "working");
        assert!(resume(&pool, "ledger").await.unwrap());
        assert!(!resume(&pool, "ledger").await.unwrap());
        assert!(pause(&pool, &rt, "nope", "x").await.is_err());

        // Paused, then force-closed: the pause survives the close, and a reopen clears it.
        assert!(pause(&pool, &rt, "ledger", "session:lead").await.unwrap());
        transition(
            &pool,
            "ledger",
            LaneStatus::Closed,
            Some("forced: done by hand"),
        )
        .await
        .unwrap();
        assert!(is_paused(&pool, "ledger").await.unwrap());
        assert!(pause(&pool, &rt, "ledger", "x").await.is_err());
        transition(&pool, "ledger", LaneStatus::Working, Some("note: reopened"))
            .await
            .unwrap();
        assert!(is_paused(&pool, "ledger").await.unwrap());
        let reasons: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT reason FROM lane_history WHERE lane_key = 'ledger' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(reasons.contains(&Some("paused".into())));
        assert!(reasons.contains(&Some("resumed".into())));
    }
