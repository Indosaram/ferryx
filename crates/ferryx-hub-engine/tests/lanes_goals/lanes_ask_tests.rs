    use ferryx_hub_engine::lanes::ask::*;
    use ferryx_hub_engine::lanes::evidence::RemoteVerifier;
    use ferryx_hub_engine::lanes::evidence::ReportError;
    use ferryx_hub_engine::lanes::evidence::ReportInput;
    use ferryx_hub_engine::lanes::evidence::ReportKind;
    use ferryx_hub_engine::lanes::evidence::Reporter;
    use ferryx_hub_engine::lanes::evidence;
    use ferryx_hub_engine::lanes::evidence::Receipt;
    use ferryx_hub_engine::lanes::state::{insert_lane, set_pane, transition, LaneStatus};

    struct NoRemote;
    #[async_trait::async_trait]
    impl RemoteVerifier for NoRemote {
        async fn verify(&self, _cwd: &std::path::Path, _receipt: &Receipt) -> bool {
            false
        }
    }

    fn worker(pane: &str) -> Reporter {
        Reporter {
            host_id: "local".into(),
            session_id: pane.into(),
        }
    }

    #[tokio::test]
    async fn a_typed_ask_is_open_until_the_next_report() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "l1", "L1", "lead", "/tmp", "done")
            .await
            .unwrap();
        transition(&pool, "l1", LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        set_pane(&pool, "l1", "pane-1").await.unwrap();
        assert_eq!(open_question(&pool, "l1", 0).await.unwrap(), None);

        ask(
            &pool,
            &worker("pane-1"),
            &NoRemote,
            "l1",
            "Which staging token?",
            1_000,
        )
        .await
        .unwrap();
        assert_eq!(
            open_question(&pool, "l1", 0).await.unwrap().as_deref(),
            Some("Which staging token?")
        );
        // An ask from before the run started is not this run's question.
        assert_eq!(open_question(&pool, "l1", 2_000).await.unwrap(), None);

        let progress = ReportInput {
            lane_key: "l1",
            kind: ReportKind::Progress,
            text: "carrying on",
            files: &[],
            receipts: &[],
        };
        evidence::report(&pool, &worker("pane-1"), &NoRemote, &progress, 3_000)
            .await
            .unwrap();
        assert_eq!(
            open_question(&pool, "l1", 0).await.unwrap(),
            None,
            "a later report answers it"
        );
    }

    #[tokio::test]
    async fn only_the_lane_worker_can_ask() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "l1", "L1", "lead", "/tmp", "done")
            .await
            .unwrap();
        transition(&pool, "l1", LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        set_pane(&pool, "l1", "pane-1").await.unwrap();
        let refused = ask(&pool, &worker("pane-2"), &NoRemote, "l1", "May I?", 1_000).await;
        assert!(
            matches!(refused, Err(ReportError::NotLaneWorker { .. })),
            "{refused:?}"
        );
        let empty = ask(&pool, &worker("pane-1"), &NoRemote, "l1", "  ", 1_000).await;
        assert!(matches!(empty, Err(ReportError::Invalid(_))), "{empty:?}");
        assert_eq!(open_question(&pool, "l1", 0).await.unwrap(), None);
    }
