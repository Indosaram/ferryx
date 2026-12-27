use super::*;

/// `panel.lanes` goes out on the process-wide `PANEL_EVENTS` channel through the process-wide
/// `PANEL_LANES` dedup slot, so a publish from one test landing inside another's window breaks the
/// other's frame or dedup assertions. Every test that publishes or asserts `panel.lanes` holds this.
static PANEL_LANES_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Without this test an unchanged callback could flood the owner channel, or a changed PR
/// with an unchanged lifecycle revision could be suppressed by comparing revisions only.
#[tokio::test]
async fn panel_lanes_suppresses_identical_content_but_publishes_pr_and_settle_changes() {
    use ferryx_hub::lanes::lifecycle::{self, LaneLifecycleModel, LifecycleOp};
    let _serial = PANEL_LANES_TEST_LOCK.lock().await;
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
    let mut wire = json!(model);
    wire["keyFormat"] = json!(2);
    assert_eq!(
        next_lanes().expect("initial frame"),
        json!({ "type": PANEL_LANES_EVENT, "model": wire })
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

/// IS-5 for row state: a lifecycle write through the daemon's own hub reaches every desktop at
/// once as `panel.lanes`, not at the next 5-minute PR sync pass. A stale write changed nothing and
/// publishes nothing. The frame is printed so the gate log shows the exact wire.
#[tokio::test]
async fn a_lifecycle_apply_through_the_local_hub_publishes_one_panel_lanes_frame() {
    let _serial = PANEL_LANES_TEST_LOCK.lock().await;
    set_lease_gate(None);
    let pool = ferryx_hub::storage::memory().await.expect("database");
    let effects = CountingEffects::new();
    let (launch, _) = test_launch(pool.clone(), HubConfig::default(), &effects);
    publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
    // Unique to this test: the panel channel is process-wide, so frames are matched by key.
    let key = format!("w:mach-pro~ferryx/live-{}", uuid::Uuid::new_v4().simple());
    let mut events = subscribe_panel_events();
    let mut frames_naming = |key: &str| {
        use tokio::sync::broadcast::error::TryRecvError;
        let mut found = Vec::new();
        loop {
            match events.try_recv() {
                Ok(frame) => {
                    if frame["type"] == PANEL_LANES_EVENT && frame.to_string().contains(key) {
                        found.push(frame);
                    }
                }
                // Frames from tests running beside this one can overrun the channel; keep reading.
                Err(TryRecvError::Lagged(_)) => {}
                Err(_) => return found,
            }
        }
    };
    let body = json!({
        "worktreeKey": key, "workspaceId": "mach-pro~ferryx", "path": "/code/ferryx/live",
        "action": "pin", "pinned": true, "expectedRevision": 0,
    });
    let (status, answer) = lane_lifecycle_local("apply", body.clone())
        .await
        .expect("the local hub answers");
    assert_eq!(status, 200, "{answer}");
    let frames = frames_naming(&key);
    assert_eq!(frames.len(), 1, "{frames:?}");
    println!("PANEL_LANES_FRAME {}", frames[0]);
    let model = &frames[0]["model"];
    assert_eq!(model["keyFormat"], 2);
    let row = &model["sections"][0]["rows"][0];
    assert_eq!(model["sections"][0]["workspaceId"], "mach-pro~ferryx");
    assert_eq!(row["worktreeKey"], key.as_str());
    assert_eq!(row["effectiveState"], "pinned");
    assert_eq!(
        *row, answer["row"],
        "the frame carries the row the write answered"
    );

    let (status, _) = lane_lifecycle_local("apply", body)
        .await
        .expect("the local hub answers");
    assert_eq!(status, 409, "the undo guard refused the replay");
    let (status, _) = lane_lifecycle_local("read", Value::Null)
        .await
        .expect("the local hub answers");
    assert_eq!(status, 200);
    assert!(
        frames_naming(&key).is_empty(),
        "a refused write and a read publish nothing"
    );
    slot_set(&SUPERVISOR_VIEW, None);
    slot_set(&SUPERVISOR_LAUNCH, None);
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
        unsupervised_hosts: Vec::new(),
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

/// A computer paired without a machine grant never reaches the supervisor, so the panel names it;
/// one paired with a machine grant is supervised and is not listed.
#[tokio::test]
async fn the_panel_names_a_paired_computer_the_supervisor_may_not_act_on() {
    use crate::paired_host::inventory::{GrantScope, Inventory, Pairing};
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().to_path_buf();
    let service = ferryx_foundation::blocking::run_blocking(move || {
        let mut inventory = Inventory::open(&directory).unwrap();
        for (machine, label, grant_scope) in [
            ("studio", "Studio", GrantScope::Mirror),
            ("lab", "Lab", GrantScope::Machine),
        ] {
            inventory
                .pair(&Pairing {
                    relay_origin: "https://relay.example".into(),
                    machine_id: machine.into(),
                    display_label: label.into(),
                    grant_scope,
                    device_token: format!("fixture-bearer-token-{machine}"),
                })
                .unwrap();
        }
        drop(inventory);
        Ok(crate::paired_host::service::PairedHostService::open(
            directory,
        ))
    })
    .await
    .unwrap();
    let state = Arc::new(RemoteGatewayState::new(
        Arc::new(crate::terminal::TerminalService::default()),
        crate::WorkspaceRegistry::new(),
    ));
    state.set_paired_hosts(service);

    let snapshot = supervisor_panel(&state).await;

    assert_eq!(snapshot.unsupervised_hosts, ["Studio"]);
}
