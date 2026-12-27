    use ferryx_hub_engine::lanes::supervised::*;
    use serde_json::json;
    use ferryx_hub_engine::goals::types::GoalMode;
    use ferryx_hub_engine::lanes::pause::pause;
    use ferryx_hub_engine::lanes::state::{insert_lane, set_pane, transition, LaneStatus};

    #[tokio::test]
    async fn live_lanes_carry_their_pane_goal_and_pause() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let rt = ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread();
        insert_lane(&pool, "ledger", "Ledger", "lead", "/repo", "file marker")
            .await
            .unwrap();
        transition(&pool, "ledger", LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        set_pane(&pool, "ledger", "pane-1").await.unwrap();
        insert_lane(&pool, "old", "Old", "lead", "/repo", "file marker")
            .await
            .unwrap();
        transition(&pool, "old", LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        transition(&pool, "old", LaneStatus::Failed, Some("gave up"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO external_sessions(lane_key, goal, send_key, cursor_revision, cursor_text) VALUES('ledger','Get tests green','ext-ledger','r','')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO session_watches(target, added_at) VALUES('local:pane-2','2026-10-23T00:00:00Z'),('ssh:box:pane-3','2026-10-23T00:00:01Z')")
            .execute(&pool)
            .await
            .unwrap();

        let lanes = supervised_lanes(&pool).await.unwrap();
        assert_eq!(lanes.len(), 1, "a failed lane is not supervised: {lanes:?}");
        assert_eq!(lanes[0].session_id.as_deref(), Some("pane-1"));
        assert_eq!(lanes[0].goal.as_deref(), Some("Get tests green"));
        assert!(!lanes[0].paused);
        assert_eq!(lanes[0].last_reason.as_deref(), Some("launched"));
        assert!(!session_paused(&pool, "pane-1").await.unwrap());

        assert!(pause(&pool, &rt, "ledger", "desktop").await.unwrap());
        let paused = &supervised_lanes(&pool).await.unwrap()[0];
        assert!(paused.paused);
        assert_eq!(paused.last_reason.as_deref(), Some("paused"));
        assert!(session_paused(&pool, "pane-1").await.unwrap());
        assert!(!session_paused(&pool, "pane-2").await.unwrap());

        assert_eq!(
            watched_local_sessions(&pool).await.unwrap(),
            vec!["pane-2".to_string()]
        );
    }

    /// The serialized shape of a contract-less lane, exactly as it was before goal contracts.
    #[test]
    fn a_lane_without_a_contract_serializes_byte_identically_to_before() {
        let lane = SupervisedLane {
            key: "ledger".into(),
            title: "Ledger".into(),
            status: "working".into(),
            session_id: Some("pane-1".into()),
            cwd: "/repo".into(),
            goal: None,
            paused: false,
            last_activity_at: "2026-10-24T00:00:00Z".into(),
            last_reason: Some("launched".into()),
            goal_contract: None,
        };
        assert_eq!(
            serde_json::to_string(&lane).unwrap(),
            r#"{"key":"ledger","title":"Ledger","status":"working","sessionId":"pane-1","cwd":"/repo","goal":null,"paused":false,"lastActivityAt":"2026-10-24T00:00:00Z","lastReason":"launched"}"#
        );
    }

    #[tokio::test]
    async fn a_lane_with_a_contract_carries_its_goal_view() {
        use ferryx_hub_engine::goals::contract::{set_contract, RequirementSpec};
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "goal", "Goal", "lead", "/repo", "file marker")
            .await
            .unwrap();
        insert_lane(&pool, "plain", "Plain", "lead", "/repo", "file marker")
            .await
            .unwrap();
        let spec = RequirementSpec {
            id: "r1".into(),
            text: "tests pass".into(),
            verifier: "cargo test".into(),
        };
        set_contract(&pool, "goal", &[spec], GoalMode::Supervised, 5)
            .await
            .unwrap();

        let lanes = supervised_lanes(&pool).await.unwrap();
        let goal = lanes.iter().find(|lane| lane.key == "goal").unwrap();
        let plain = lanes.iter().find(|lane| lane.key == "plain").unwrap();
        assert!(plain.goal_contract.is_none());
        assert!(!serde_json::to_value(plain)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("goalContract"));
        let view = goal.goal_contract.as_ref().unwrap();
        assert_eq!(view.turn_limit, 5);
        assert_eq!(view.requirements[0].id, "r1");
        let json = serde_json::to_value(goal).unwrap();
        assert_eq!(json["goalContract"]["mode"], "supervised");
        assert_eq!(
            json["goalContract"]["requirements"][0]["evidenceRefs"],
            serde_json::json!([])
        );
        assert_eq!(
            json["goalContract"]["pendingRevisions"],
            serde_json::json!([])
        );
    }

    #[tokio::test]
    async fn a_lane_without_history_has_no_last_reason() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "fresh", "Fresh", "lead", "/repo", "file marker")
            .await
            .unwrap();

        let lanes = supervised_lanes(&pool).await.unwrap();

        assert_eq!(lanes[0].last_reason, None);
    }
