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

    fn delta(thread_id: &str, turn_id: &str, seq: u64, text: &str) -> ChatEvent {
        ChatEvent::TurnDelta {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            request_id: "req-1".to_owned(),
            delta: text.to_owned(),
            seq,
        }
    }

    fn activity(
        thread_id: &str,
        turn_id: &str,
        state: ActivityState,
        label: Option<&str>,
    ) -> ChatEvent {
        ChatEvent::ActivityChanged {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            state,
            label: label.map(str::to_owned),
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
    fn live_tracker_enforces_monotonic_deltas_and_dedups_activity_states() {
        let mut tracker = LiveStreamTracker::default();

        assert!(tracker.accept(&delta("thr-1", "turn-1", 0, "he")));
        assert!(tracker.accept(&delta("thr-1", "turn-1", 1, "llo")));
        // Duplicate and out-of-order deltas are dropped.
        assert!(!tracker.accept(&delta("thr-1", "turn-1", 1, "dup")));
        assert!(!tracker.accept(&delta("thr-1", "turn-1", 0, "old")));
        // A different turn on the same thread starts independently at seq 0.
        assert!(tracker.accept(&delta("thr-1", "turn-2", 0, "new")));
        // A different thread starts independently at seq 0.
        assert!(tracker.accept(&delta("thr-2", "turn-1", 0, "other")));

        // Activity transitions forward; duplicate consecutive states are suppressed.
        assert!(tracker.accept(&activity("thr-1", "turn-1", ActivityState::Thinking, None)));
        assert!(!tracker.accept(&activity("thr-1", "turn-1", ActivityState::Thinking, None)));
        assert!(tracker.accept(&activity(
            "thr-1",
            "turn-1",
            ActivityState::RunningTool,
            Some("bash")
        )));
        assert!(tracker.accept(&activity(
            "thr-1",
            "turn-1",
            ActivityState::WaitingForInput,
            Some("approve?")
        )));
        assert!(tracker.accept(&activity("thr-1", "turn-1", ActivityState::Idle, None)));

        // Authoritative TurnAssistant clears the turn's tracking entry.
        let assistant = chat_event(&stream("turn_assistant", Some("hello"))).expect("reply");
        assert!(tracker.accept(&assistant));
        assert!(tracker.accept(&delta("thr-1", "turn-1", 0, "restarted")));
    }

    #[test]
    fn chat_event_forwards_error_request_origin_and_turn_cancelled() {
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

        let mut cancel_stream = stream("turn_cancelled", Some("partial output"));
        cancel_stream.assistant_turn_id = Some("asst-1".into());
        cancel_stream.request_id = Some("req-c1".into());
        let cancelled = chat_event(&cancel_stream).expect("cancelled");
        assert!(matches!(
            cancelled,
            ChatEvent::TurnCancelled {
                ref thread_id,
                turn_id: Some(ref user_tid),
                assistant_turn_id: Some(ref asst_tid),
                request_id: Some(ref req),
                partial_content: Some(ref partial),
                ..
            } if thread_id == "thr-1"
                && user_tid == "turn-1"
                && asst_tid == "asst-1"
                && req == "req-c1"
                && partial == "partial output"
        ));
    }

    #[test]
    fn live_tracker_prunes_deques_and_handles_turn_error_cancelled_and_tool_calls() {
        let mut tracker = LiveStreamTracker::default();
        assert!(tracker.accept(&delta("thr-1", "asst-1", 0, "a")));
        assert!(tracker.accept(&activity("thr-1", "asst-1", ActivityState::Thinking, None)));
        assert_eq!(tracker.seq_order.len(), 1);
        assert_eq!(tracker.activity_order.len(), 1);

        // ToolCallUpdated is accepted monotonically by seq and deduped on duplicate/older seq.
        let tool = |seq: u64, status: &str| ChatEvent::ToolCallUpdated {
            thread_id: "thr-1".into(),
            turn_id: "asst-1".into(),
            request_id: "req-1".into(),
            call_id: "call-1".into(),
            name: "bash".into(),
            status: status.into(),
            summary: Some("ls".into()),
            ok: None,
            seq,
        };
        assert!(!tracker.accept(&tool(0, "running")));
        assert!(tracker.accept(&tool(1, "running")));
        assert!(!tracker.accept(&tool(1, "running")));
        assert!(tracker.accept(&tool(2, "completed")));

        // TurnCancelled with assistant_turn_id clears that turn and prunes VecDeques cleanly.
        assert!(tracker.accept(&ChatEvent::TurnCancelled {
            thread_id: "thr-1".into(),
            parent_thread_id: None,
            turn_id: Some("user-1".into()),
            assistant_turn_id: Some("asst-1".into()),
            request_id: Some("req-1".into()),
            partial_content: Some("a".into()),
            created_at: "2026-12-25T00:00:00Z".into(),
        }));
        assert!(tracker.last_seq.is_empty());
        assert!(tracker.last_activity.is_empty());
        assert!(tracker.seq_order.is_empty());
        assert!(tracker.activity_order.is_empty());

        // TurnError carries user_turn.turn_id, so it clears the whole thread including assistant stream.
        assert!(tracker.accept(&delta("thr-2", "asst-2", 0, "hi")));
        assert!(tracker.accept(&activity(
            "thr-2",
            "asst-2",
            ActivityState::RunningTool,
            Some("grep")
        )));
        assert!(tracker.accept(&ChatEvent::TurnError {
            thread_id: "thr-2".into(),
            parent_thread_id: None,
            turn_id: Some("user-2".into()),
            request_id: Some("req-2".into()),
            error: "boom".into(),
            created_at: "2026-12-25T00:00:00Z".into(),
        }));
        assert!(tracker.last_seq.is_empty());
        assert!(tracker.last_activity.is_empty());
        assert!(tracker.seq_order.is_empty());
        assert!(tracker.activity_order.is_empty());

        // TurnCancelled without assistant_turn_id clears the entire thread.
        assert!(tracker.accept(&delta("thr-3", "asst-3", 0, "x")));
        assert!(tracker.accept(&ChatEvent::TurnCancelled {
            thread_id: "thr-3".into(),
            parent_thread_id: None,
            turn_id: Some("user-3".into()),
            assistant_turn_id: None,
            request_id: Some("req-3".into()),
            partial_content: None,
            created_at: "2026-12-25T00:00:00Z".into(),
        }));
        assert!(tracker.last_seq.is_empty());
        assert!(tracker.seq_order.is_empty());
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
    async fn turn_delta_and_activity_frames_reach_owner_channel() {
        let mut owner_channel = crate::hub_runtime::subscribe_panel_events();
        let root = tempfile::tempdir().expect("tempdir");
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let state = daemon.remote_state();
        let marker = format!("thr-{}", uuid::Uuid::new_v4().simple());

        publish(state, &delta(&marker, "turn-1", 1, "chunk"));
        publish(
            state,
            &activity(&marker, "turn-1", ActivityState::RunningTool, Some("grep")),
        );

        let mut got_delta = false;
        let mut got_activity = false;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !(got_delta && got_activity) {
                let frame = owner_channel.recv().await.expect("owner channel open");
                if frame["payload"]["threadId"] != marker.as_str() {
                    continue;
                }
                assert_eq!(frame["type"], ops::SUPERVISOR_CHAT_FRAME);
                match frame["payload"]["kind"].as_str() {
                    Some("turnDelta") => {
                        assert_eq!(frame["payload"]["seq"], 1);
                        assert_eq!(frame["payload"]["delta"], "chunk");
                        got_delta = true;
                    }
                    Some("activityChanged") => {
                        assert_eq!(frame["payload"]["state"], "running_tool");
                        assert_eq!(frame["payload"]["label"], "grep");
                        got_activity = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("both live frames arrive");
    }

    #[tokio::test]
    async fn everything_a_turn_streamed_is_forwarded_before_its_reply() {
        let root = tempfile::tempdir().expect("temp dir");
        let mut owner_channel = crate::hub_runtime::subscribe_panel_events();
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        let forwarder = spawn(Arc::clone(daemon.remote_state()));
        let marker = format!("thr-{}", uuid::Uuid::new_v4().simple());

        // Both buses hold every event before the forwarder first runs.
        let mut expected = Vec::new();
        for turn in 0..8 {
            let turn_id = format!("turn-{turn}");
            ferryx_hub::supervisor_chat::cancel::live_bus()
                .send(delta(&marker, &turn_id, 1, "chunk"))
                .expect("the forwarder listens");
            ferryx_hub::supervisor_chat::chat_bus()
                .send(ChatStreamEvent {
                    thread_id: marker.clone(),
                    turn_id: Some(turn_id.clone()),
                    ..stream("turn_assistant", Some("chunk"))
                })
                .expect("the forwarder listens");
            expected.push(turn_id);
        }

        let mut streamed = Vec::new();
        let mut settled = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while settled.len() < expected.len() {
                let frame = owner_channel.recv().await.expect("owner channel open");
                if frame["payload"]["threadId"] != marker.as_str() {
                    continue;
                }
                let turn_id = frame["payload"]["turnId"]
                    .as_str()
                    .expect("turn id")
                    .to_owned();
                match frame["payload"]["kind"].as_str() {
                    Some("turnDelta") => streamed.push(turn_id),
                    Some("turnAssistant") => {
                        assert!(streamed.contains(&turn_id), "{turn_id} settled too early");
                        settled.push(turn_id);
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("every turn settles");
        forwarder.abort();
        assert_eq!(settled, expected);
    }
