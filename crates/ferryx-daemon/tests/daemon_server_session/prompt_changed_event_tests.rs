use super::*;

#[test]
fn timeout_and_lagged_resync_reach_desktop_subscribers() {
    let (desktop, mut events) = broadcast::channel(4);
    for reason in ["sessionReadTimeout", "observationsLagged"] {
        emit_panel_resync(&desktop, reason);
        let event = events.try_recv().unwrap();
        assert_eq!(event.event, SUPERVISOR_PANEL_EVENT);
        assert_eq!(event.payload["type"], "panel.resync");
        assert_eq!(event.payload["reason"], reason);
    }
}

#[tokio::test]
async fn ssh_no_mirror_ack_records_the_local_read_watermark() {
    let server = DaemonServer::new();
    assert!(
        ferryx_daemon::remote::server::agent_control_service::acknowledge_read_episode(
            &server.remote_state,
            "ssh-no-mirror",
            None
        )
    );
    assert!(server.remote_state.agent_events.read_state("ssh-no-mirror"));
}

#[test]
fn a_malformed_prompt_frame_is_not_relayed_as_null() {
    assert!(prompt_changed_event("{not json").is_none());
    assert!(prompt_changed_event("null").is_none());
    assert!(prompt_changed_event("").is_none());
}

#[test]
fn a_filter_frame_is_relayed_with_its_session() {
    let observation = ferryx_daemon::agent_control::events::AgentObservation {
        sequence: 1,
        session_id: "s-1".into(),
        state: ferryx_daemon::agent_control::AgentControlState::Blocked,
        state_source: ferryx_daemon::agent_control::AgentStateSource::Screen,
        tier: ferryx_daemon::agent_control::AgentTier::Screen,
        prompt_id: Some("p-1".into()),
        kind: None,
        screen_revision: Some("r-1".into()),
        state_since_ms: None,
        screen_changed_at_ms: None,
        read: false,
        completed_at_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
    };
    let frame = ferryx_daemon::agent_control::events::PromptChangeFilter::default()
        .frame(&observation)
        .expect("a first reading sends a frame");
    let event = prompt_changed_event(&frame).expect("a filter frame is relayed");
    assert_eq!(event.event, "agentPromptChanged");
    assert_eq!(event.payload["sessionId"], "s-1");
    assert_eq!(event.payload["promptId"], "p-1");
}

/// The daemon relays an agent-bus prompt change to its desktop subscribers.
#[tokio::test]
async fn a_published_prompt_change_reaches_the_desktop_event_stream() {
    let server = DaemonServer::new();
    let mut desktop = server.remote_event_tx.subscribe();
    server
        .remote_state
        .agent_events
        .publish(ferryx_daemon::agent_control::events::ObservationDraft {
            session_id: "relay-pane".into(),
            state: ferryx_daemon::agent_control::AgentControlState::Blocked,
            state_source: ferryx_daemon::agent_control::AgentStateSource::Screen,
            tier: ferryx_daemon::agent_control::AgentTier::Screen,
            prompt_id: Some("relay-prompt".into()),
            kind: None,
            screen_revision: Some("relay-rev".into()),
            workspace_id: None,
            outcome: None,
            lease_expires_at_ms: None,
            interrupted: false,
        });
    let event = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match desktop.recv().await {
                Ok(event) if event.event == "agentPromptChanged" => return event,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("the desktop stream closed"),
            }
        }
    })
    .await
    .expect("agentPromptChanged reaches the desktop stream");
    assert_eq!(event.payload["sessionId"], "relay-pane");
    assert_eq!(event.payload["promptId"], "relay-prompt");
}

/// The daemon relays an owner-panel `panel.session` frame to its desktop subscribers as
/// `supervisor_panel_event`. `DaemonServer::new` subscribes to the panel channel before it
/// returns, and the desktop receiver is subscribed before the frame is published.
#[tokio::test]
async fn a_published_panel_session_reaches_the_desktop_event_stream() {
    use ferryx_hub_proto::supervisor::panel_contract::{FleetSession, SessionRef};
    let server = DaemonServer::new();
    let mut desktop = server.remote_event_tx.subscribe();
    // The panel channel is process-wide; a unique ref tells this frame from other tests'.
    let session_ref = SessionRef::new("relay-host", &format!("relay-{}", uuid::Uuid::new_v4()));
    ferryx_daemon::hub_runtime::publish_panel_session(&FleetSession {
        session_ref: session_ref.clone(),
        host_id: "relay-host".into(),
        host_label: "This computer".into(),
        title: "relay".into(),
        cwd: "/work/relay".into(),
        agent: "claude".into(),
        state: "idle".into(),
        state_source: "telemetry".into(),
        screen_readable: true,
        event_sequence: None,
        fault_id: None,
        fault_at_ms: None,
        agent_reported_at_ms: None,
        output_at_ms: None,
        screen_working: None,
        state_since_ms: None,
        screen_changed_at_ms: None,
        pending_prompt: None,
        last_assistant_line: None,
        updated_at_ms: 1,
        stale: false,
        health: None,
        attention: None,
        reason: None,
        branch: None,
        episode_id: None,
        completed_at_ms: None,
        turn_duration_ms: None,
        last_seen_at_ms: None,
        lease_expires_at_ms: None,
        outcome: None,
        workspace_id: None,
        settled_at_ms: None,
        snooze_until_ms: None,
        triage_revision: None,
        last_action: None,
        summary_text: None,
        summary_updated_at_ms: None,
        summary_stale: None,
        account_id: None,
        account_label: None,
        host_resource_ref: None,
        delivery_state: None,
        draft_held: None,
        unsupervised: None,
    });
    let event = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match desktop.recv().await {
                Ok(event)
                    if event.event == SUPERVISOR_PANEL_EVENT
                        && event.payload["sessionRef"] == session_ref.as_str() =>
                {
                    return event
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("the desktop stream closed"),
            }
        }
    })
    .await
    .expect("panel.session reaches the desktop stream as supervisor_panel_event");
    assert_eq!(event.payload["type"], "panel.session");
    assert_eq!(event.payload["session"]["title"], "relay");
}

#[test]
fn a_repaint_under_the_same_prompt_is_not_a_prompt_change() {
    let observation =
        |prompt: Option<&str>, revision: &str| ferryx_daemon::agent_control::events::AgentObservation {
            sequence: 1,
            session_id: "s".into(),
            state: ferryx_daemon::agent_control::AgentControlState::Blocked,
            state_source: ferryx_daemon::agent_control::AgentStateSource::Screen,
            tier: ferryx_daemon::agent_control::AgentTier::Screen,
            prompt_id: prompt.map(str::to_string),
            kind: None,
            screen_revision: Some(revision.into()),
            state_since_ms: None,
            screen_changed_at_ms: None,
            read: false,
            completed_at_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
        };
    let mut shown = HashMap::new();
    assert!(
        prompt_moved(&mut shown, &observation(Some("p"), "r1")),
        "a first prompt is news"
    );
    assert!(
        !prompt_moved(&mut shown, &observation(Some("p"), "r2")),
        "a repaint is not"
    );
    assert!(
        prompt_moved(&mut shown, &observation(Some("p~1"), "r2")),
        "a new occurrence is"
    );
    assert!(
        prompt_moved(&mut shown, &observation(None, "r3")),
        "the card leaving is"
    );
    assert!(
        !prompt_moved(&mut shown, &observation(None, "r4")),
        "a repaint with no card is not"
    );
}
