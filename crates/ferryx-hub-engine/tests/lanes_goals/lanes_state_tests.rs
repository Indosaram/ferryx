use ferryx_hub_engine::lanes::state::*;

#[test]
fn every_status_pair_matches_the_ported_table() {
    for from in LaneStatus::ALL {
        for to in LaneStatus::ALL {
            let ordinary = to.allowed_from(None).contains(&from);
            let forced = to
                .allowed_from(Some("forced: admin requested"))
                .contains(&from);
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
                to.allowed_from(Some(GOAL_CONVERGED_REASON)).contains(&from),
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
                to.allowed_from(Some(GOAL_CANCELLED_REASON)).contains(&from),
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
