    use ferryx_hub_engine::secretary::deliver::*;
    use ferryx_hub_engine::supervisor::ChannelProvider;
    use chrono::DateTime;
    use ferryx_hub_engine::secretary::store::Origin;
    use chrono::Utc;
    use std::str::FromStr as _;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::supervisor::{bind_channel, ensure_identity, ChannelAddress};

    const OWNER: &str = "slack:T1:U-owner";

    fn now() -> DateTime<Utc> {
        ferryx_hub_engine::secretary::tools::unstamp("2026-12-10T00:00:00Z").unwrap()
    }

    #[tokio::test]
    async fn an_app_origin_is_written_to_the_transcript_once() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let origin = Origin {
            principal: OWNER.into(),
            adapter: "desktop".into(),
            message_id: "app:1".into(),
            binding_id: None,
        };
        let target = target_of(&pool, &origin).await.unwrap();
        assert_eq!(target, Target::App);
        let delivery = Delivery {
            job_id: "rem-1",
            due_at: "2026-12-10T00:00:00.000Z",
            outcome: "delivered",
            note: None,
            text: "Reminder: call mom",
        };
        assert!(deliver(&pool, &target, &delivery, now()).await.unwrap());
        assert!(!deliver(&pool, &target, &delivery, now()).await.unwrap());
        let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM supervisor_app_transcript")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(texts, vec!["Reminder: call mom".to_owned()]);
    }

    #[tokio::test]
    async fn a_bound_slack_origin_is_queued_in_its_thread_once() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let address = ChannelAddress {
            provider: ChannelProvider::SLACK,
            workspace_id: "T1".into(),
            account_id: "B1".into(),
            channel_id: "C1".into(),
            thread_id: "111.222".into(),
            owner_principal: OWNER.into(),
        };
        let binding = bind_channel(&pool, &identity.supervisor_id, &address, None, None)
            .await
            .unwrap();
        let origin = Origin {
            principal: OWNER.into(),
            adapter: "slack".into(),
            message_id: "C1/111.333".into(),
            binding_id: Some(binding.binding_id),
        };
        let target = target_of(&pool, &origin).await.unwrap();
        let expected = ferryx_hub_engine::supervisor::goal_report::session_of(
            ChannelProvider::SLACK,
            "C1",
            "111.222",
            OWNER,
        )
        .storage_key();
        assert_eq!(
            target,
            Target::Session {
                key: expected.clone(),
                origin_message_id: Some("C1/111.333".into())
            }
        );
        let delivery = Delivery {
            job_id: "rem-2",
            due_at: "2026-12-10T00:00:00.000Z",
            outcome: "delivered",
            note: None,
            text: "Reminder: ship it",
        };
        assert!(deliver(&pool, &target, &delivery, now()).await.unwrap());
        assert!(!deliver(&pool, &target, &delivery, now()).await.unwrap());
        let queued: Vec<String> =
            sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ?")
                .bind(&expected)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(queued, vec!["Reminder: ship it".to_owned()]);
    }

    #[tokio::test]
    async fn a_chat_origin_without_its_binding_falls_back_to_the_app() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let origin = Origin {
            principal: OWNER.into(),
            adapter: "telegram".into(),
            message_id: "telegram:1".into(),
            binding_id: Some("00000000-0000-0000-0000-000000000000".into()),
        };
        assert_eq!(target_of(&pool, &origin).await.unwrap(), Target::App);
    }
