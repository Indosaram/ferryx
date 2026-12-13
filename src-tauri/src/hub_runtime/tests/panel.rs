use super::*;

/// Without this test an unchanged callback could flood the owner channel, or a changed PR
/// with an unchanged lifecycle revision could be suppressed by comparing revisions only.
#[tokio::test]
async fn panel_lanes_suppresses_identical_content_but_publishes_pr_and_settle_changes() {
    use ferryx_hub::lanes::lifecycle::{self, LaneLifecycleModel, LifecycleOp};
    let pool = ferryx_hub::storage::memory().await.expect("database");
    let now = "2026-11-15T00:00:00Z";
    lifecycle::apply(&pool, "w:publication/ledger", "publication", "/code/ledger", &LifecycleOp::Activate, None, now)
        .await.expect("active row");
    let mut model: LaneLifecycleModel = lifecycle::model(&pool, now).await.expect("model");
    let mut events = subscribe_panel_events();
    let mut next_lanes = || {
        while let Ok(frame) = events.try_recv() {
            if frame["type"] == PANEL_LANES_EVENT { return Some(frame); }
        }
        None
    };
    publish_panel_lanes(&model);
    assert_eq!(next_lanes().expect("initial frame"), json!({ "type": PANEL_LANES_EVENT, "model": model }));
    publish_panel_lanes(&model.clone());
    assert!(next_lanes().is_none(), "same content is not republished");

    let row = &mut model.sections[0].rows[0];
    row.pull_request = Some(ferryx_hub::lanes::pull_request::LanePullRequest {
        lane_key: "ledger".into(), repo: "acme/ledger".into(), pr_number: 12, state: "merged".into(),
        url: "https://github.com/acme/ledger/pull/12".into(), title: "Ledger".into(),
        head_branch: "lane/ledger".into(), observed_at: now.into(),
    });
    publish_panel_lanes(&model);
    let merged = next_lanes().expect("PR change frame");
    assert_eq!(merged["model"]["sections"][0]["rows"][0]["pullRequest"]["state"], "merged");
    model.sections[0].rows[0].effective_state = "settled".into();
    model.sections[0].rows[0].state = "settled".into();
    publish_panel_lanes(&model);
    assert_eq!(next_lanes().expect("settle frame")["model"]["sections"][0]["rows"][0]["effectiveState"], "settled");
    publish_panel_lanes(&model);
    assert!(next_lanes().is_none(), "settled content is also deduplicated");
}
