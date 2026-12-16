use super::*;

/// Without this test an unchanged callback could flood the owner channel, or a changed PR
/// with an unchanged lifecycle revision could be suppressed by comparing revisions only.
#[tokio::test]
async fn panel_lanes_suppresses_identical_content_but_publishes_pr_and_settle_changes() {
    use ferryx_hub::lanes::lifecycle::{self, LaneLifecycleModel, LifecycleOp};
    let pool = ferryx_hub::storage::memory().await.expect("database");
    let now = "2026-11-15T00:00:00Z";
    lifecycle::apply(
        &pool,
        "w:publication/ledger",
        "publication",
        "/code/ledger",
        &LifecycleOp::Activate,
        None,
        now,
    )
    .await
    .expect("active row");
    let mut model: LaneLifecycleModel = lifecycle::model(&pool, now).await.expect("model");
    let mut events = subscribe_panel_events();
    let mut next_lanes = || {
        while let Ok(frame) = events.try_recv() {
            if frame["type"] == PANEL_LANES_EVENT {
                return Some(frame);
            }
        }
        None
    };
    publish_panel_lanes(&model);
    assert_eq!(
        next_lanes().expect("initial frame"),
        json!({ "type": PANEL_LANES_EVENT, "model": model })
    );
    publish_panel_lanes(&model.clone());
    assert!(next_lanes().is_none(), "same content is not republished");

    let row = &mut model.sections[0].rows[0];
    row.pull_request = Some(ferryx_hub::lanes::pull_request::LanePullRequest {
        lane_key: "ledger".into(),
        repo: "acme/ledger".into(),
        pr_number: 12,
        state: "merged".into(),
        url: "https://github.com/acme/ledger/pull/12".into(),
        title: "Ledger".into(),
        head_branch: "lane/ledger".into(),
        observed_at: now.into(),
        head_sha: None,
        checks_state: None,
    });
    publish_panel_lanes(&model);
    let merged = next_lanes().expect("PR change frame");
    assert_eq!(
        merged["model"]["sections"][0]["rows"][0]["pullRequest"]["state"],
        "merged"
    );
    model.sections[0].rows[0].effective_state = "settled".into();
    model.sections[0].rows[0].state = "settled".into();
    publish_panel_lanes(&model);
    assert_eq!(
        next_lanes().expect("settle frame")["model"]["sections"][0]["rows"][0]["effectiveState"],
        "settled"
    );
    publish_panel_lanes(&model);
    assert!(
        next_lanes().is_none(),
        "settled content is also deduplicated"
    );
}

#[test]
fn the_panel_snapshot_carries_the_pr_lane_feed_with_each_failing_check() {
    use ferryx_hub::supervisor::panel_contract::PanelSnapshot;
    use ferryx_hub::supervisor::pr_lane::{
        CheckState, PrCheck, PrCheckState, PrLane, PrLaneKind, PullRequest,
    };
    let empty = PanelSnapshot {
        decisions: Vec::new(),
        handling: Vec::new(),
        sessions: Vec::new(),
        log: Vec::new(),
        rules: Vec::new(),
        paused: false,
        setup_required: false,
        work: Vec::new(),
        pr_lane: None,
    };
    let before = serde_json::to_value(with_pr_lane(empty.clone(), None)).unwrap();
    assert!(
        before.get("prLane").is_none(),
        "no lane before the first refresh"
    );

    let lane = PrLane {
        prs: vec![PullRequest {
            url: "https://github.com/o/r/pull/7".into(),
            title: "Fix build".into(),
            number: 7,
            repo: "o/r".into(),
            head_ref_name: "feat/fix".into(),
            is_draft: false,
            review_decision: None,
            checks: CheckState::Failure,
            pr_checks: vec![
                PrCheck {
                    name: "lint".into(),
                    state: PrCheckState::Failing,
                    details_url: Some("https://ci.example/lint".into()),
                    truncated_hint: false,
                },
                PrCheck {
                    name: "unit".into(),
                    state: PrCheckState::Passing,
                    details_url: None,
                    truncated_hint: false,
                },
            ],
            review_requested: false,
            updated_at: "2026-12-10T00:00:00Z".into(),
            lane: PrLaneKind::Failing,
        }],
        outage: None,
        refreshed_at_ms: 9,
    };
    let snapshot = with_pr_lane(empty, Some(&lane));
    let wire = serde_json::to_value(&snapshot).unwrap();
    let feed = &wire["prLane"];
    assert_eq!(feed["status"], json!({ "kind": "ok" }));
    assert_eq!(feed["refreshedAtMs"], 9);
    assert_eq!(feed["outage"], Value::Null);
    let pr = &feed["prs"][0];
    assert_eq!(pr["lane"], "failing");
    assert_eq!(pr["checks"], "failure");
    assert_eq!(
        pr["prChecks"][0],
        json!({ "name": "lint", "state": "failing", "detailsUrl": "https://ci.example/lint", "truncatedHint": false })
    );
    assert_eq!(pr["prChecks"][1]["state"], "passing");
    let read: PanelSnapshot = serde_json::from_value(wire).unwrap();
    assert_eq!(read.pr_lane, Some(lane.feed()));
}
