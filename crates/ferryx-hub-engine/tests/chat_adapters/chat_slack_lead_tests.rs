    use ferryx_hub_engine::chat::slack_lead::*;
    use ferryx_hub_engine::chat::session::SessionKey;

    #[tokio::test]
    async fn the_lead_is_the_owner_dm_omo_keeps() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let dm = SessionKey::new("slack", None::<String>, "D0DM", None::<String>, "U0OWNER")
            .with_bot_id("U0BOT")
            .storage_key();
        sqlx::query("INSERT INTO sessions(session_key, platform, guild_id, channel_id, thread_id, user_id, state_json, updated_at) VALUES(?, 'slack', NULL, 'D0DM', NULL, 'U0OWNER', '{}', '2026-10-22T00:00:00+00:00')")
            .bind(&dm)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            owner_dm_lead(&pool, "U0OWNER", None).await.as_deref(),
            Some(dm.as_str())
        );
        assert_eq!(owner_dm_lead(&pool, "U0OTHER", None).await, None);
        let opened = owner_dm_lead(&pool, "U0OTHER", Some(("D0NEW".into(), "U0BOT".into())))
            .await
            .unwrap();
        let key = SessionKey::from_storage_key(&opened).unwrap();
        assert_eq!(key.channel_id, "D0NEW");
        assert_eq!(key.bot_id.as_deref(), Some("U0BOT"));
        assert_eq!(
            known_owner_dm(&pool, "U0OTHER").await.as_deref(),
            Some(opened.as_str())
        );
    }
