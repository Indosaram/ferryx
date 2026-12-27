    use ferryx_hub_engine::goals::contract::*;
    use ferryx_hub_engine::goals::types::GoalError;
    use ferryx_hub_engine::goals::types::GoalMode;
    use ferryx_hub_engine::goals::types::ProposalState;
    use ferryx_hub_engine::goals::types::RequirementStatus;
    use sqlx::SqlitePool;
    use ferryx_hub_engine::goals::types::StopReason;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::lanes::state::insert_lane;

    fn spec(id: &str) -> RequirementSpec {
        RequirementSpec {
            id: id.into(),
            text: format!("requirement {id}"),
            verifier: format!("check {id}"),
        }
    }

    async fn lane_pool() -> SqlitePool {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "lane-a", "A", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn set_mode_changes_only_the_mode() {
        let pool = lane_pool().await;
        set_contract(&pool, "lane-a", &[spec("r1")], GoalMode::Supervised, 7)
            .await
            .unwrap();
        let changed = set_mode(&pool, "lane-a", GoalMode::Full).await.unwrap();
        assert_eq!(changed.mode, GoalMode::Full);
        assert_eq!(changed.revision, 1);
        assert!(matches!(
            set_mode(&pool, "missing", GoalMode::Off).await,
            Err(GoalError::NoContract(_))
        ));
    }

    #[tokio::test]
    async fn a_contract_round_trips_through_storage() {
        let pool = lane_pool().await;
        let written = set_contract(
            &pool,
            "lane-a",
            &[spec("r1"), spec("r2")],
            GoalMode::Full,
            7,
        )
        .await
        .unwrap();
        let read = contract_of(&pool, "lane-a").await.unwrap().unwrap();
        assert_eq!(written, read);
        assert_eq!(read.mode, GoalMode::Full);
        assert_eq!(read.turn_limit, 7);
        assert_eq!(read.turns_used, 0);
        assert_eq!(read.revision, 1);
        assert_eq!(read.stop_reason, None);
        assert_eq!(read.proposal, None);
        let ids: Vec<&str> = read
            .requirements
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, ["r1", "r2"]);
        assert!(read
            .requirements
            .iter()
            .all(|item| item.status == RequirementStatus::Pending && item.evidence.is_empty()));
        assert_eq!(read.requirements[1].verifier, "check r2");
        assert!(contract_of(&pool, "missing").await.unwrap().is_none());

        record_stop(&pool, "lane-a", StopReason::TurnLimit, Some("20 of 20"))
            .await
            .unwrap();
        set_proposal(
            &pool,
            "lane-a",
            "run the tests",
            &["g1".to_owned()],
            ProposalState::AwaitingApproval,
            Some("hub-goal-lane-a-1"),
        )
        .await
        .unwrap();
        let read = contract_of(&pool, "lane-a").await.unwrap().unwrap();
        assert_eq!(read.stop_reason, Some(StopReason::TurnLimit));
        assert_eq!(read.stop_detail.as_deref(), Some("20 of 20"));
        let proposal = read.proposal.unwrap();
        assert_eq!(proposal.state, ProposalState::AwaitingApproval);
        assert_eq!(proposal.gap_ids, ["g1"]);
        assert!(proposal.at.is_some());
        clear_stop(&pool, "lane-a").await.unwrap();
        assert_eq!(
            contract_of(&pool, "lane-a")
                .await
                .unwrap()
                .unwrap()
                .stop_reason,
            None
        );
    }

    #[tokio::test]
    async fn an_empty_contract_is_refused() {
        let pool = lane_pool().await;
        let error = set_contract(&pool, "lane-a", &[], GoalMode::Supervised, 20)
            .await
            .unwrap_err();
        assert!(matches!(error, GoalError::EmptyContract));
        assert!(contract_of(&pool, "lane-a").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_stale_revision_is_refused_and_the_row_is_unchanged() {
        let pool = lane_pool().await;
        set_contract(&pool, "lane-a", &[spec("r1")], GoalMode::Supervised, 20)
            .await
            .unwrap();
        let replaced = set_contract(
            &pool,
            "lane-a",
            &[spec("r1"), spec("r2")],
            GoalMode::Supervised,
            20,
        )
        .await
        .unwrap();
        assert_eq!(replaced.revision, 2);
        let error = update_requirement(
            &pool,
            "lane-a",
            "r1",
            RequirementStatus::Met,
            &["sig:0".to_owned()],
            1,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            GoalError::RevisionChanged {
                expected: 1,
                actual: 2
            }
        ));
        let read = contract_of(&pool, "lane-a").await.unwrap().unwrap();
        assert_eq!(read.requirements[0].status, RequirementStatus::Pending);
        assert!(read.requirements[0].evidence.is_empty());
        assert!(matches!(
            update_requirement(&pool, "lane-a", "nope", RequirementStatus::Unmet, &[], 2).await,
            Err(GoalError::UnknownRequirement { .. })
        ));
    }

    #[tokio::test]
    async fn the_turn_limit_refuses_the_turn_after_the_limit() {
        let pool = lane_pool().await;
        set_contract(&pool, "lane-a", &[spec("r1")], GoalMode::Full, 2)
            .await
            .unwrap();
        assert_eq!(bump_turns(&pool, "lane-a").await.unwrap(), 1);
        assert_eq!(bump_turns(&pool, "lane-a").await.unwrap(), 2);
        assert!(matches!(
            bump_turns(&pool, "lane-a").await,
            Err(GoalError::TurnLimit { limit: 2 })
        ));
        assert_eq!(
            contract_of(&pool, "lane-a")
                .await
                .unwrap()
                .unwrap()
                .turns_used,
            2
        );
        assert!(matches!(
            bump_turns(&pool, "missing").await,
            Err(GoalError::NoContract(_))
        ));
    }

    #[tokio::test]
    async fn the_mode_check_rejects_an_unknown_mode() {
        let pool = lane_pool().await;
        set_contract(&pool, "lane-a", &[spec("r1")], GoalMode::Supervised, 20)
            .await
            .unwrap();
        let refused = sqlx::query("UPDATE lane_goal SET mode = 'auto' WHERE lane_key = 'lane-a'")
            .execute(&pool)
            .await;
        assert!(refused.is_err());
        assert!("auto".parse::<GoalMode>().is_err());
        assert_eq!(
            contract_of(&pool, "lane-a").await.unwrap().unwrap().mode,
            GoalMode::Supervised
        );
    }

    #[tokio::test]
    async fn all_met_needs_every_requirement_met_or_waived() {
        let pool = lane_pool().await;
        let contract = set_contract(
            &pool,
            "lane-a",
            &[spec("r1"), spec("r2")],
            GoalMode::Supervised,
            20,
        )
        .await
        .unwrap();
        let revision = contract.revision;
        update_requirement(
            &pool,
            "lane-a",
            "r1",
            RequirementStatus::Met,
            &["sig:0".to_owned()],
            revision,
        )
        .await
        .unwrap();
        let partial = contract_of(&pool, "lane-a").await.unwrap().unwrap();
        assert!(!all_met(&partial), "r2 is still pending");
        update_requirement(
            &pool,
            "lane-a",
            "r2",
            RequirementStatus::Met,
            &["git:clean".to_owned()],
            revision,
        )
        .await
        .unwrap();
        let done = contract_of(&pool, "lane-a").await.unwrap().unwrap();
        assert!(all_met(&done));
        assert_eq!(done.requirements[0].evidence, ["sig:0"]);
        let mut waived = done.clone();
        waived.requirements[1].status = RequirementStatus::Waived;
        assert!(all_met(&waived));
        let mut empty = done;
        empty.requirements.clear();
        assert!(!all_met(&empty));
    }

    #[tokio::test]
    async fn a_sent_proposal_blocks_replacing_the_contract() {
        let pool = lane_pool().await;
        set_contract(&pool, "lane-a", &[spec("r1")], GoalMode::Full, 20)
            .await
            .unwrap();
        set_proposal(
            &pool,
            "lane-a",
            "do it",
            &["g1".to_owned()],
            ProposalState::Sent,
            Some("hub-goal-lane-a-1"),
        )
        .await
        .unwrap();
        assert!(matches!(
            set_contract(&pool, "lane-a", &[spec("r2")], GoalMode::Full, 20).await,
            Err(GoalError::TurnInFlight(_))
        ));
        assert!(!set_proposal_state(
            &pool,
            "lane-a",
            ProposalState::Superseded,
            Some(&[ProposalState::Pending, ProposalState::AwaitingApproval][..]),
        )
        .await
        .unwrap());
        assert!(
            set_proposal_state(&pool, "lane-a", ProposalState::Discarded, None)
                .await
                .unwrap()
        );
        let replaced = set_contract(&pool, "lane-a", &[spec("r2")], GoalMode::Full, 20)
            .await
            .unwrap();
        assert_eq!(replaced.revision, 2);
        assert_eq!(replaced.requirements[0].id, "r2");
    }

    #[tokio::test]
    async fn set_contract_clears_an_uncertain_proposal_and_stop_reason() {
        let pool = lane_pool().await;
        set_contract(&pool, "lane-a", &[spec("r1")], GoalMode::Full, 20)
            .await
            .unwrap();
        set_proposal(
            &pool,
            "lane-a",
            "do it",
            &["g1".to_owned()],
            ProposalState::Pending,
            Some("hub-goal-lane-a-1"),
        )
        .await
        .unwrap();
        assert!(
            set_proposal_state(&pool, "lane-a", ProposalState::Uncertain, None)
                .await
                .unwrap()
        );
        record_stop(
            &pool,
            "lane-a",
            StopReason::DeliveryUncertain,
            Some("SEND_TIMEOUT"),
        )
        .await
        .unwrap();
        let replaced = set_contract(&pool, "lane-a", &[spec("r2")], GoalMode::Full, 20)
            .await
            .unwrap();
        assert_eq!(replaced.revision, 2);
        assert_eq!(replaced.stop_reason, None);
        assert_eq!(replaced.proposal, None);
        let read = contract_of(&pool, "lane-a").await.unwrap().unwrap();
        assert_eq!(read.stop_reason, None);
        assert_eq!(read.proposal, None);
    }
