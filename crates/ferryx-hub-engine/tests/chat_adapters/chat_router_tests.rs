    use ferryx_hub_engine::chat::router::*;
    use ferryx_hub_core::agent_control::AgentOp;
    use sha2::Digest as _;
    use ferryx_hub_core::agent_control::AgentControl as _;
    use ferryx_hub_core::agent_control::RecordingControl;

    #[test]
    fn a_thread_route_beats_a_channel_route_and_a_negative_id_is_rejected() {
        let router = ProfileRouter::from_json(
            r#"[{"channel":"10","model":"channel"},{"thread":300,"channel":10,"model":"thread"}]"#,
        );
        let matched = router.match_route(None, 10, Some(300)).unwrap();
        assert_eq!(matched.model.as_deref(), Some("thread"));
        let channel = router.match_route(None, 10, None).unwrap();
        assert_eq!(channel.model.as_deref(), Some("channel"));
        let error = serde_json::from_str::<ProfileRoute>(r#"{"channel":-1}"#);
        assert!(error.is_err());
    }

    #[tokio::test]
    async fn inbound_slack_text_is_fenced_and_sent_without_a_screen_read() {
        let control = RecordingControl::default();
        let profiles = ProfileRouter::new(vec![]);
        let inbound = Inbound {
            platform: "slack".into(),
            guild_id: None,
            channel_id: "C1".into(),
            thread_id: None,
            user_id: "U1".into(),
            text: "status?".into(),
            parent_chat_id: None,
            reply_to_message_id: None,
            event_id: Some("1.0".into()),
        };
        let op = route_inbound(&inbound, &profiles, "meta-pane", &control)
            .await
            .unwrap();
        match op {
            AgentOp::Send {
                session_id, text, ..
            } => {
                assert_eq!(session_id, "meta-pane");
                assert!(text.contains("origin: slack channel=C1 user=U1"));
                assert!(text.contains("status?"));
            }
            other => panic!("expected a send, got {other:?}"),
        }
        assert!(control
            .ops()
            .iter()
            .all(|(_, op)| !matches!(op, AgentOp::Read { .. })));
    }
