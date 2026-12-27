    use ferryx_hub_engine::goals::turns::*;
    use sqlx::SqlitePool;
    use ferryx_hub_engine::goals::types::TurnOrigin;
    use ferryx_hub_engine::lanes::state::{insert_lane, set_pane};

    async fn lane_pool() -> SqlitePool {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "ledger", "Ledger", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        set_pane(&pool, "ledger", "pane-1").await.unwrap();
        pool
    }

    async fn turn_rows(pool: &SqlitePool) -> Vec<(i64, String, Option<String>)> {
        sqlx::query_as("SELECT seq, origin, text_excerpt FROM lane_turns ORDER BY seq")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[test]
    fn request_ids_map_to_turn_origins() {
        for id in [
            "slack-approval:local:pane-1:rev-42:prompt-9",
            "chat-lane:ledger-1700",
            "lane-ledger-owner-msg7",
        ] {
            assert_eq!(
                origin_for_request_id(Some(id)),
                Some(TurnOrigin::HumanCorrection),
                "{id}"
            );
        }
        assert_eq!(
            origin_for_request_id(Some("hub-goal-ledger-3")),
            Some(TurnOrigin::SupervisorProposal)
        );
        assert_eq!(origin_for_request_id(Some("hub-auto-prompt-3")), None);
        assert_eq!(origin_for_request_id(Some("lane-ledger-drive-2")), None);
        assert_eq!(origin_for_request_id(None), None);
    }

    #[tokio::test]
    async fn a_relayed_send_is_a_human_correction_with_a_capped_redacted_excerpt() {
        let pool = lane_pool().await;
        let text = format!(
            "use token sk-abcdefghijklmnop and run --owner-token secret123 then {}",
            "word ".repeat(100)
        );
        let turn = record_send_turn(&pool, "pane-1", Some("lane-ledger-owner-msg7"), &text)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(turn.origin, TurnOrigin::HumanCorrection);
        assert_eq!(turn.seq, 1);
        let stored = turn.text_excerpt.unwrap();
        assert!(stored.chars().count() <= TURN_EXCERPT_MAX_CHARS);
        assert!(!stored.contains("sk-abcdefghijklmnop"));
        assert!(!stored.contains("secret123"));
        assert!(stored.contains("[redacted]"));
        let rows = turn_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "human_correction");
        assert_eq!(rows[0].2.as_deref(), Some(stored.as_str()));
    }

    #[tokio::test]
    async fn a_supervisor_send_is_a_supervisor_proposal_and_other_ids_record_nothing() {
        let pool = lane_pool().await;
        let sent = record_send_turn(&pool, "pane-1", Some("hub-goal-ledger-1"), "run the tests")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent.origin, TurnOrigin::SupervisorProposal);
        assert_eq!(sent.text_excerpt.as_deref(), Some("run the tests"));
        assert!(
            record_send_turn(&pool, "pane-1", Some("hub-auto-prompt-3"), "1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(record_send_turn(&pool, "pane-1", None, "1")
            .await
            .unwrap()
            .is_none());
        assert!(record_send_turn(&pool, "pane-9", Some("chat-x-1"), "hi")
            .await
            .unwrap()
            .is_none());
        let turns = turns_of(&pool, "ledger").await.unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].origin, TurnOrigin::SupervisorProposal);
    }

    #[tokio::test]
    async fn a_supervisor_turn_and_a_keystroke_turn_are_recorded_in_sequence() {
        let pool = lane_pool().await;
        let sent = record_turn(
            &pool,
            "ledger",
            TurnOrigin::SupervisorProposal,
            Some("run the tests"),
            Some("r3"),
        )
        .await
        .unwrap();
        assert_eq!(sent.seq, 1);
        let typed = record_keystroke_turn(&pool, "pane-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(typed.seq, 2);
        assert_eq!(typed.text_excerpt, None);
        assert!(record_keystroke_turn(&pool, "not-a-lane")
            .await
            .unwrap()
            .is_none());
        let rows = turn_rows(&pool).await;
        assert_eq!(
            rows,
            vec![
                (
                    1,
                    "supervisor_proposal".to_owned(),
                    Some("run the tests".to_owned())
                ),
                (2, "human_correction".to_owned(), None),
            ]
        );
    }

    #[tokio::test]
    async fn the_latest_human_turn_after_a_time_is_found() {
        let pool = lane_pool().await;
        record_turn_at(
            &pool,
            "ledger",
            TurnOrigin::HumanCorrection,
            Some("first"),
            None,
            "2026-10-24T10:00:00+00:00",
        )
        .await
        .unwrap();
        record_turn_at(
            &pool,
            "ledger",
            TurnOrigin::SupervisorProposal,
            Some("next"),
            None,
            "2026-10-24T10:05:00+00:00",
        )
        .await
        .unwrap();
        assert!(
            latest_human_after(&pool, "ledger", "2026-10-24T10:01:00+00:00")
                .await
                .unwrap()
                .is_none()
        );
        record_turn_at(
            &pool,
            "ledger",
            TurnOrigin::HumanCorrection,
            None,
            None,
            "2026-10-24T10:06:00Z",
        )
        .await
        .unwrap();
        let found = latest_human_after(&pool, "ledger", "2026-10-24T10:01:00+00:00")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.seq, 3);
        assert_eq!(found.text_excerpt, None);
        assert!(
            latest_human_after(&pool, "ledger", "2026-10-24T10:06:00+00:00")
                .await
                .unwrap()
                .is_none()
        );
        assert!(latest_human_after(&pool, "ledger", "yesterday")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn the_schema_refuses_an_overlong_excerpt_and_an_unknown_origin() {
        let pool = lane_pool().await;
        let long = "x".repeat(TURN_EXCERPT_MAX_CHARS + 1);
        assert!(sqlx::query("INSERT INTO lane_turns(lane_key, seq, origin, text_excerpt, at) VALUES('ledger', 1, 'other', ?, 'now')")
            .bind(long)
            .execute(&pool)
            .await
            .is_err());
        assert!(sqlx::query(
            "INSERT INTO lane_turns(lane_key, seq, origin, at) VALUES('ledger', 1, 'robot', 'now')"
        )
        .execute(&pool)
        .await
        .is_err());
    }
