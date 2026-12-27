    use ferryx_hub_engine::lanes::posts::*;

    #[test]
    fn an_uncertain_send_is_not_retried() {
        let mut post = Post {
            source: "status".into(),
            thread: Some("slack:C0123:1.2".into()),
            body: "working".into(),
            nonce: "n".into(),
            state: PostState::Sending,
            message_id: None,
            error: None,
        };
        apply_outcome(&mut post, SendOutcome::Ambiguous);
        assert_eq!(post.state, PostState::Uncertain);
        apply_outcome(&mut post, SendOutcome::Ack("1".into()));
        assert_eq!(post.state, PostState::Uncertain);
        assert!(post.message_id.is_none());
    }

    #[tokio::test]
    async fn a_status_post_is_stored_once_and_can_be_marked_sent() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        assert!(enqueue(
            &pool,
            "gate",
            Some("slack:C0123:1.2"),
            "status",
            "🔄 lane gate: Ship"
        )
        .await
        .unwrap());
        assert!(
            !enqueue(&pool, "gate", Some("slack:C0123:1.2"), "status", "again")
                .await
                .unwrap()
        );
        let raw: String = sqlx::query_scalar(
            "SELECT text FROM lane_transcript WHERE lane_key = 'gate' AND role = 'thread_post'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let mut post: Post = serde_json::from_str(&raw).unwrap();
        apply_outcome(&mut post, SendOutcome::Ack("1700.0002".into()));
        store(&pool, "gate", &post).await.unwrap();
        let stored: String = sqlx::query_scalar(
            "SELECT json_extract(text, '$.state') FROM lane_transcript WHERE lane_key = 'gate'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored, "sent");
    }
