use super::*;

fn stream(event_type: &str, content: Option<&str>) -> ChatStreamEvent {
    ChatStreamEvent {
        event_type: event_type.to_owned(),
        thread_id: "thr-1".to_owned(),
        parent_thread_id: Some("thr-0".to_owned()),
        turn_id: Some("turn-1".to_owned()),
        role: None,
        content: content.map(str::to_owned),
        stamp_id: Some("stamp-1".to_owned()),
        created_at: "2026-12-16T00:00:00Z".to_owned(),
        ..ChatStreamEvent::default()
    }
}

#[test]
fn hub_turns_become_chat_events_and_a_new_thread_is_not_one() {
    let user = chat_event(&stream("turn_user", Some("hello"))).expect("user turn");
    assert_eq!(
        serde_json::to_value(&user).unwrap(),
        json!({"kind": "turnUser", "threadId": "thr-1", "parentThreadId": "thr-0",
                   "turnId": "turn-1", "content": "hello", "createdAt": "2026-12-16T00:00:00Z"})
    );
    let reply = chat_event(&stream("turn_assistant", Some("hi"))).expect("reply");
    assert!(matches!(
        reply,
        ChatEvent::TurnAssistant { ref stamp_id, .. } if stamp_id.as_deref() == Some("stamp-1")
    ));
    let failed = chat_event(&stream("turn_error", Some("harness exited 1"))).expect("error");
    assert!(matches!(
        failed,
        ChatEvent::TurnError { ref error, .. } if error == "harness exited 1"
    ));
    assert_eq!(chat_event(&stream("thread_created", Some("title"))), None);
}

#[test]
fn chat_event_forwards_error_request_and_origin_and_no_cancel() {
    let mut user_stream = stream("turn_user", Some("hello"));
    user_stream.request_id = Some("req-u1".into());
    user_stream.origin_machine_id = Some("mach-a".into());
    let user = chat_event(&user_stream).expect("user");
    assert!(matches!(
        user,
        ChatEvent::TurnUser {
            request_id: Some(ref req),
            origin_machine_id: Some(ref origin),
            ..
        } if req == "req-u1" && origin == "mach-a"
    ));

    let mut assistant_stream = stream("turn_assistant", Some("reply"));
    assistant_stream.request_id = Some("req-u1".into());
    assistant_stream.origin_machine_id = Some("mach-a".into());
    let assistant = chat_event(&assistant_stream).expect("assistant");
    assert!(matches!(
        assistant,
        ChatEvent::TurnAssistant {
            request_id: Some(ref req),
            ..
        } if req == "req-u1"
    ));

    let mut err_stream = stream("turn_error", None);
    err_stream.error = Some("provider timeout".into());
    err_stream.request_id = Some("req-e1".into());
    let err = chat_event(&err_stream).expect("error");
    assert!(matches!(
        err,
        ChatEvent::TurnError {
            ref error,
            request_id: Some(ref req),
            ..
        } if error == "provider timeout" && req == "req-e1"
    ));

    // A stopped turn is no chat event: panes stop their own runs.
    assert_eq!(chat_event(&stream("turn_cancelled", Some("partial"))), None);
}
}

#[tokio::test]
async fn a_chat_event_reaches_the_owner_channel_as_a_supervisor_chat_frame() {
    let mut owner_channel = crate::hub_runtime::subscribe_panel_events();
    let root = tempfile::tempdir().expect("tempdir");
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let state = daemon.remote_state();
    let marker = format!("thr-{}", uuid::Uuid::new_v4().simple());
    let event = ChatEvent::TurnError {
        thread_id: marker.clone(),
        parent_thread_id: None,
        turn_id: None,
        request_id: Some("req-1".into()),
        error: "boom".into(),
        created_at: "2026-12-16T00:00:00Z".into(),
    };
    publish(state, &event);
    let frame = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let frame = owner_channel.recv().await.expect("owner channel open");
            if frame["payload"]["threadId"] == marker.as_str() {
                return frame;
            }
        }
    })
    .await
    .expect("the frame arrives");
    assert_eq!(frame["type"], ops::SUPERVISOR_CHAT_FRAME);
    assert_eq!(frame["payload"]["kind"], "turnError");
    let relayed = crate::hub_runtime::holder_events::relayed(
        &crate::hub_runtime::holder_refs::HolderNames::default(),
        &frame.to_string(),
    );
    assert_eq!(
        relayed.map(|(event, payload)| (event, payload["threadId"].clone())),
        Some((ops::SUPERVISOR_CHAT_EVENT, json!(marker))),
        "a standby relays the frame to its desktop as a chat event"
    );
}

#[tokio::test]
async fn every_stored_turn_is_forwarded_in_order() {
    let root = tempfile::tempdir().expect("temp dir");
    let mut owner_channel = crate::hub_runtime::subscribe_panel_events();
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let forwarder = spawn(Arc::clone(daemon.remote_state()));
    let marker = format!("thr-{}", uuid::Uuid::new_v4().simple());

    // The bus holds every event before the forwarder first runs.
    let mut expected = Vec::new();
    for turn in 0..8 {
        let turn_id = format!("turn-{turn}");
        ferryx_hub::supervisor_chat::chat_bus()
            .send(ChatStreamEvent {
                thread_id: marker.clone(),
                turn_id: Some(turn_id.clone()),
                ..stream("turn_assistant", Some("chunk"))
            })
            .expect("the forwarder listens");
        expected.push(turn_id);
    }

    let mut settled = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while settled.len() < expected.len() {
            let frame = owner_channel.recv().await.expect("owner channel open");
            if frame["payload"]["threadId"] != marker.as_str() {
                continue;
            }
            assert_eq!(frame["payload"]["kind"], "turnAssistant");
            settled.push(
                frame["payload"]["turnId"]
                    .as_str()
                    .expect("turn id")
                    .to_owned(),
            );
        }
    })
    .await
    .expect("every turn arrives");
    forwarder.abort();
    assert_eq!(settled, expected);
}
