    use ferryx_hub_engine::sessions::external::*;
    use ferryx_hub_engine::chat::session::SessionKey;

    #[test]
    fn an_unchanged_revision_adds_no_screen_text_and_a_suffix_is_the_diff() {
        assert_eq!(screen_diff("hello", "hello\nnext"), "\nnext");
        assert_eq!(screen_diff("", "hello"), "");
    }

    #[tokio::test]
    async fn adopting_a_pane_with_a_claim_line_on_screen_claims_nothing() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let lead =
            SessionKey::new("slack", None::<String>, "C1", None::<String>, "U1").storage_key();
        let baseline = PaneSnapshot {
            revision: "1".into(),
            screen: "old [CLAIM_DONE] ext-1 | historical".into(),
            history: vec!["[CLAIM_DONE] ext-1 | historical".into()],
        };
        adopt(
            &pool,
            AdoptRequest {
                key: "ext-1",
                goal: "goal",
                lead: &lead,
                cwd: "/tmp",
                session_id: "pane",
                done_signals: "file marker",
                baseline: &baseline,
            },
        )
        .await
        .unwrap();
        let stored: (String, Option<String>) =
            sqlx::query_as("SELECT status, claim_evidence FROM lanes WHERE key = 'ext-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, ("working".to_owned(), None));
    }
