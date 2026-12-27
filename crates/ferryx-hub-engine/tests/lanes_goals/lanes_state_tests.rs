    use ferryx_hub_engine::lanes::state::*;
    use ferryx_hub_core::storage::WriteTx as _;

    #[test]
    fn every_status_pair_matches_the_ported_table() {
        for from in LaneStatus::ALL {
            for to in LaneStatus::ALL {
                let ordinary = from.can_transition_to(to, None);
                let forced = from.can_transition_to(to, Some("forced: admin requested"));
                let expected = matches!(
                    (from, to),
                    (LaneStatus::Queued, LaneStatus::Working)
                        | (LaneStatus::Queued, LaneStatus::Failed)
                        | (LaneStatus::Working, LaneStatus::Blocked)
                        | (LaneStatus::Working, LaneStatus::DoneClaimed)
                        | (LaneStatus::Working, LaneStatus::Failed)
                        | (LaneStatus::Blocked, LaneStatus::Working)
                        | (LaneStatus::Blocked, LaneStatus::DoneClaimed)
                        | (LaneStatus::Blocked, LaneStatus::Failed)
                        | (LaneStatus::DoneClaimed, LaneStatus::VerifiedDone)
                        | (LaneStatus::DoneClaimed, LaneStatus::NotDone)
                        | (LaneStatus::NotDone, LaneStatus::Working)
                        | (LaneStatus::NotDone, LaneStatus::DoneClaimed)
                        | (LaneStatus::VerifiedDone, LaneStatus::Closed)
                        | (LaneStatus::Closed, LaneStatus::Working)
                        | (LaneStatus::Failed, LaneStatus::Working)
                );
                assert_eq!(ordinary, expected, "{from:?} -> {to:?}");
                let expected_forced =
                    matches!((from, to), (LaneStatus::Working, LaneStatus::Closed)) || expected;
                assert_eq!(forced, expected_forced, "forced {from:?} -> {to:?}");
                let expected_converged = expected
                    || (to == LaneStatus::VerifiedDone
                        && matches!(
                            from,
                            LaneStatus::Queued
                                | LaneStatus::Working
                                | LaneStatus::Blocked
                                | LaneStatus::NotDone
                        ));
                assert_eq!(
                    from.can_transition_to(to, Some(GOAL_CONVERGED_REASON)),
                    expected_converged,
                    "converged {from:?} -> {to:?}"
                );
                // An owner stop ends the lane wherever it is still open.
                let expected_cancelled = expected
                    || (to == LaneStatus::Failed
                        && matches!(
                            from,
                            LaneStatus::Queued
                                | LaneStatus::Working
                                | LaneStatus::Blocked
                                | LaneStatus::DoneClaimed
                                | LaneStatus::NotDone
                        ));
                assert_eq!(
                    from.can_transition_to(to, Some(GOAL_CANCELLED_REASON)),
                    expected_cancelled,
                    "cancelled {from:?} -> {to:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn not_done_can_claim_again_but_cannot_block() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "retry", "retry", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        for status in [
            LaneStatus::Working,
            LaneStatus::DoneClaimed,
            LaneStatus::NotDone,
        ] {
            transition(&pool, "retry", status, None).await.unwrap();
        }
        assert!(matches!(
            transition(&pool, "retry", LaneStatus::Blocked, None).await,
            Err(LaneTransitionError::IllegalTransition { .. })
        ));
        assert_eq!(
            status_of(&pool, "retry").await.unwrap(),
            Some(LaneStatus::NotDone)
        );
        transition(
            &pool,
            "retry",
            LaneStatus::DoneClaimed,
            Some("new evidence"),
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&pool, "retry").await.unwrap(),
            Some(LaneStatus::DoneClaimed)
        );
    }

    #[test]
    fn safe_reason_prefixes_bookkeeping_words() {
        assert_eq!(safe_reason("reopened"), "note: reopened");
        assert_eq!(safe_reason("owner asked"), "owner asked");
    }

    #[tokio::test]
    async fn verified_done_is_refused_until_the_lane_is_done_claimed() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(&pool, "lane-a", "A", "lead", "/tmp", "file marker")
            .await
            .unwrap();
        let error = transition(&pool, "lane-a", LaneStatus::VerifiedDone, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            LaneTransitionError::IllegalTransition { .. }
        ));
        transition(&pool, "lane-a", LaneStatus::Working, None)
            .await
            .unwrap();
        transition(&pool, "lane-a", LaneStatus::DoneClaimed, Some("claim"))
            .await
            .unwrap();
        transition(&pool, "lane-a", LaneStatus::VerifiedDone, None)
            .await
            .unwrap();
        assert_eq!(
            status_of(&pool, "lane-a").await.unwrap(),
            Some(LaneStatus::VerifiedDone)
        );
    }

    #[tokio::test]
    async fn only_one_remediation_lane_can_be_live_at_a_time() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert!(insert_lane_sole_live(
            &pool,
            "cron-fix-a-0001",
            "cron-fix-",
            "t",
            "lead",
            "/tmp",
            "done"
        )
        .await
        .unwrap());
        assert!(
            !insert_lane_sole_live(
                &pool,
                "cron-fix-b-0002",
                "cron-fix-",
                "t",
                "lead",
                "/tmp",
                "done"
            )
            .await
            .unwrap(),
            "a second problem cannot open a pane while the first lane is live"
        );
        // A lane of another kind neither takes nor frees the remediation slot.
        insert_lane(&pool, "other-0003", "t", "lead", "/tmp", "done")
            .await
            .unwrap();
        assert!(
            !insert_lane_sole_live(
                &pool,
                "cron-fix-d-0005",
                "cron-fix-",
                "t",
                "lead",
                "/tmp",
                "done"
            )
            .await
            .unwrap(),
            "an unrelated lane does not free the remediation slot"
        );
        // Settling the live lane frees the slot for the next problem. `closed` is reachable only
        // from `verified_done`, so the lane settles the way a real one does.
        for next in [
            LaneStatus::Working,
            LaneStatus::DoneClaimed,
            LaneStatus::VerifiedDone,
            LaneStatus::Closed,
        ] {
            transition(&pool, "cron-fix-a-0001", next, None)
                .await
                .unwrap();
        }
        assert!(insert_lane_sole_live(
            &pool,
            "cron-fix-c-0004",
            "cron-fix-",
            "t",
            "lead",
            "/tmp",
            "done"
        )
        .await
        .unwrap());
        assert_eq!(
            status_of(&pool, "cron-fix-a-0001").await.unwrap(),
            Some(LaneStatus::Closed)
        );
    }
