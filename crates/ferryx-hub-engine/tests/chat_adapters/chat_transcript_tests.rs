    use ferryx_hub_engine::chat::transcript::*;
    use ferryx_hub_core::storage::WriteTx as _;

    #[tokio::test]
    async fn messages_are_kept_in_order() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        record(&pool, "k", "user", "hi").await.unwrap();
        record(&pool, "k", "assistant", "hello").await.unwrap();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT role, content FROM messages WHERE session_key = 'k' ORDER BY sequence",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("user".into(), "hi".into()),
                ("assistant".into(), "hello".into())
            ]
        );
    }
