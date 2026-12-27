    use ferryx_hub_engine::mirror::*;
    use ferryx_hub_engine::chat::session::SessionKey;
    use sqlx::SqlitePool;
    use ferryx_hub_core::storage::WriteTx as _;

    async fn session(pool: &SqlitePool, key: &str, channel: &str, thread: Option<&str>) {
        sqlx::query(
            "INSERT INTO sessions (session_key, platform, channel_id, thread_id, user_id, state_json) VALUES (?, 'slack', ?, ?, 'U1', '{}')",
        )
        .bind(key)
        .bind(channel)
        .bind(thread)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_cron_delivery_is_mirrored_and_handed_to_the_next_turn_exactly_once() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let key =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
        session(&pool, &key, "C1", None).await;
        assert!(mirror_cron_delivery(
            &pool,
            "morning",
            "slack",
            "C1",
            None,
            "Weather: sunny. run --owner-token abc123 now"
        )
        .await
        .unwrap());
        // No session in that channel: nothing to mirror into. The digest is never mirrored.
        assert!(
            !mirror_cron_delivery(&pool, "morning", "slack", "C9", None, "x")
                .await
                .unwrap()
        );
        assert!(!mirror_cron_delivery(
            &pool,
            ferryx_hub_engine::inbox::DIGEST_JOB_ID,
            "slack",
            "C1",
            None,
            "digest"
        )
        .await
        .unwrap());

        let briefings = peek_pending_cron_briefings(&pool, &key)
            .await
            .unwrap()
            .unwrap();
        assert!(briefings
            .text
            .starts_with("[Context: messages you already posted"));
        assert!(briefings.text.contains("(morning)\nWeather: sunny."));
        assert!(
            !briefings.text.contains("abc123"),
            "owner tokens never reach a prompt"
        );
        assert_eq!(briefings.message_ids.len(), 1);
        // Peeking does not consume; marking does.
        assert!(peek_pending_cron_briefings(&pool, &key)
            .await
            .unwrap()
            .is_some());
        mark_cron_briefings_injected(&pool, &briefings.message_ids)
            .await
            .unwrap();
        assert!(peek_pending_cron_briefings(&pool, &key)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_backlog_keeps_the_newest_deliveries_and_leaves_the_rest_pending() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        session(&pool, "k", "C1", Some("1.1")).await;
        for n in 0..5 {
            let body = format!("delivery {n} {}", "x".repeat(2000));
            assert!(
                mirror_to_session(&pool, "k", "assistant", &body, Some("cron:job"))
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            find_session_by_origin(&pool, "slack", "C1", Some("1.1"), None, None)
                .await
                .unwrap(),
            Some("k".into())
        );
        let briefings = peek_pending_cron_briefings(&pool, "k")
            .await
            .unwrap()
            .unwrap();
        assert!(briefings
            .text
            .starts_with("[Context: earlier scheduled deliveries truncated]"));
        assert!(briefings.text.contains("delivery 4"));
        assert!(!briefings.text.contains("delivery 0"));
        assert!(briefings.text.chars().count() <= MAX_BRIEFING_CHARS + 60);
        mark_cron_briefings_injected(&pool, &briefings.message_ids)
            .await
            .unwrap();
        let rest = peek_pending_cron_briefings(&pool, "k")
            .await
            .unwrap()
            .unwrap();
        // The next turn gets the next-newest pair; the oldest still waits its turn.
        assert!(rest.text.contains("delivery 2 ") && rest.text.contains("delivery 1 "));
        assert!(!rest.text.contains("delivery 3 ") && !rest.text.contains("delivery 0 "));
        mark_cron_briefings_injected(&pool, &rest.message_ids)
            .await
            .unwrap();
        let last = peek_pending_cron_briefings(&pool, "k")
            .await
            .unwrap()
            .unwrap();
        assert!(last.text.contains("delivery 0 ") && !last.text.contains("truncated"));
    }

    #[tokio::test]
    async fn hub_delivery_to_resolved_dm_channel_reaches_supervisor_briefings() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let dm_key = "5:slack|-|11:D0C9HNVUK5M|-|11:U04M1JNJM8T|11:U0C9ST69M8B";
        sqlx::query(
            "INSERT INTO sessions (session_key, platform, channel_id, thread_id, user_id, state_json) VALUES (?, 'slack', 'D0C9HNVUK5M', NULL, 'U04M1JNJM8T', '{}')",
        )
        .bind(dm_key)
        .execute(&pool)
        .await
        .unwrap();

        let notice =
            "camping-blog-daily-publish-v1: 실행이 실패했지만 원인을 자동으로 확인하지 못했습니다";
        assert!(mirror_hub_delivery(
            &pool,
            "slack",
            "D0C9HNVUK5M",
            None,
            Some("U04M1JNJM8T"),
            notice,
            "hub:outbox"
        )
        .await
        .unwrap());
        // Duplicate pending notice is not inserted twice.
        assert!(!mirror_hub_delivery(
            &pool,
            "slack",
            "D0C9HNVUK5M",
            None,
            Some("U04M1JNJM8T"),
            notice,
            "hub:outbox"
        )
        .await
        .unwrap());
        // Fallback when only user ID (`U...`) is available still resolves the owner's DM session.
        assert!(mirror_hub_delivery(
            &pool,
            "slack",
            "U04M1JNJM8T",
            None,
            Some("U04M1JNJM8T"),
            "second hub notice",
            "hub:outbox"
        )
        .await
        .unwrap());

        // A public channel with no session must NEVER leak into the owner's DM session.
        assert!(!mirror_hub_delivery(
            &pool,
            "slack",
            "C_UNMATCHED",
            None,
            Some("U04M1JNJM8T"),
            "channel-only notice",
            "hub:outbox"
        )
        .await
        .unwrap());
        // Owner tokens are always redacted before mirroring.
        assert!(mirror_hub_delivery(
            &pool,
            "slack",
            "D0C9HNVUK5M",
            None,
            Some("U04M1JNJM8T"),
            "run --owner-token secret123",
            "hub:outbox"
        )
        .await
        .unwrap());

        let briefings = peek_pending_cron_briefings(&pool, dm_key)
            .await
            .unwrap()
            .expect("hub deliveries should be pending for the supervisor");
        assert!(
            briefings.text.contains("camping-blog-daily-publish-v1"),
            "{}",
            briefings.text
        );
        assert!(
            briefings.text.contains("second hub notice"),
            "{}",
            briefings.text
        );
        assert!(
            !briefings.text.contains("channel-only notice"),
            "{}",
            briefings.text
        );
        assert!(!briefings.text.contains("secret123"), "{}", briefings.text);
        assert_eq!(briefings.message_ids.len(), 3);
    }
