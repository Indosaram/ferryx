    use ferryx_hub_engine::supervisor::ownership::*;

    #[test]
    fn unsafe_text_is_refused() {
        assert!(safe_to_send("Please report progress."));
        assert!(!safe_to_send("run `rm -rf`"));
        assert!(!safe_to_send("echo $(whoami)"));
    }

    #[tokio::test]
    async fn the_pause_key_is_written_and_cleared() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let read = || async {
            sqlx::query_scalar::<_, String>("SELECT value FROM hub_meta WHERE key = ?")
                .bind(format!("{PAUSE_KEY_PREFIX}g-1"))
                .fetch_optional(&pool)
                .await
                .unwrap()
        };
        set_paused(&pool, "g-1", true).await.unwrap();
        assert_eq!(read().await.as_deref(), Some("1"));
        set_paused(&pool, "g-1", false).await.unwrap();
        assert_eq!(read().await, None);
    }
