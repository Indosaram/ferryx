    use ferryx_hub_engine::lanes::threads::*;

    #[test]
    fn a_slack_ref_parses_and_a_status_names_its_emoji() {
        let thread = thread_ref("C0123", "1700.0001");
        assert_eq!(parse_ref(&thread), Some(("C0123", "1700.0001")));
        assert!(parse_ref("slack:nope:1").is_none());
        assert_eq!(ThreadStatus::Verifying.prefix(), "🔎 ");
        assert_eq!(ThreadStatus::Failed.prefix(), "⛔ ");
    }

    #[tokio::test]
    async fn a_binding_and_a_thread_ref_are_stored() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, last_activity_at) VALUES('gate','Gate','meta','/tmp','meta','queued','[]','2026-10-21T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let thread = thread_ref("C0123", "1700.0001");
        remember_thread_ref(&pool, "gate", &thread).await.unwrap();
        bind_lane_thread(&pool, "gate", "B1").await.unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT thread_channel_id FROM lanes WHERE key = 'gate'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, thread);
        let bot: String =
            sqlx::query_scalar("SELECT bot_id FROM lane_thread_bindings WHERE lane_key = 'gate'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(bot, "B1");
    }
