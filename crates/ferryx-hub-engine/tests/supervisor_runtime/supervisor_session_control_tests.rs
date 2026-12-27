    use ferryx_hub_core::error::Result;
    use ferryx_hub_engine::supervisor::session_control::*;
    use ferryx_hub_core::agent_control::AgentOp;
    use std::sync::Arc;
    use ferryx_hub_engine::supervisor::panel_contract::SessionRef;
    use serde_json::json;
    use async_trait::async_trait;
    use ferryx_hub_engine::supervisor::panel_contract::SessionControl as _;
    use ferryx_hub_core::agent_control::AgentControl as _;
    use ferryx_hub_core::agent_control::RecordingControl;

    fn session() -> SessionRef {
        SessionRef::new("mac", "s1")
    }

    #[tokio::test]
    async fn an_answer_without_a_screen_revision_is_refused_before_any_op() {
        let recording = Arc::new(RecordingControl::default());
        let control = AgentSessionControl::new(recording.clone());
        for revision in [None, Some(""), Some("  ")] {
            let error = control
                .answer(&session(), "p1", revision, 0)
                .await
                .unwrap_err();
            assert!(
                error.to_string().starts_with(MISSING_SCREEN_REVISION),
                "{error}"
            );
        }
        assert!(recording.ops().is_empty(), "no AgentOp::Answer was sent");
    }

    #[tokio::test]
    async fn an_answer_with_its_revision_sends_one_answer_op_to_the_session_host() {
        let recording = Arc::new(RecordingControl::default());
        let control = AgentSessionControl::new(recording.clone());
        // The default recorded result carries no receipt: no accepted request id is reported.
        assert_eq!(
            control
                .answer(&session(), "p1", Some("r7"), 2)
                .await
                .unwrap(),
            None
        );
        let ops = recording.ops();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].0.as_deref(), Some("mac"));
        match &ops[0].1 {
            AgentOp::Answer {
                session_id,
                prompt_id,
                screen_revision,
                answer,
                ..
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(prompt_id, "p1");
                assert_eq!(screen_revision, "r7");
                assert_eq!(answer, &json!({"optionIndex": 2}));
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_accepted_answer_returns_the_request_id_of_its_receipt() {
        let recording = Arc::new(RecordingControl::default());
        *recording.result.lock().unwrap() =
            json!({"receipt": {"requestId": "sup-req-9", "stage": "accepted"}});
        let control = AgentSessionControl::new(recording.clone());
        assert_eq!(
            control
                .answer(&session(), "p1", Some("r7"), 0)
                .await
                .unwrap(),
            Some("sup-req-9".to_owned())
        );
    }

    #[tokio::test]
    async fn stop_send_and_read_tail_use_the_matching_ops() {
        let recording = Arc::new(RecordingControl::default());
        *recording.result.lock().unwrap() =
            json!({"session": {"screen": {"text": "a\nb\nc\nd", "revision": "r1"}}});
        let control = AgentSessionControl::new(recording.clone());
        control.stop(&session()).await.unwrap();
        control.send(&session(), "go").await.unwrap();
        assert_eq!(control.read_tail(&session(), 2).await.unwrap(), "c\nd");
        assert_eq!(
            control.read_tail(&session(), 99).await.unwrap(),
            "a\nb\nc\nd"
        );
        let ops = recording.ops();
        assert!(matches!(&ops[0].1, AgentOp::Stop { session_id, .. } if session_id == "s1"));
        assert!(matches!(&ops[1].1, AgentOp::Send { text, .. } if text == "go"));
        assert!(matches!(&ops[2].1, AgentOp::Read { session_id } if session_id == "s1"));
    }

    /// A test gate that allows exactly the intended answer (option 0 of the fixture prompt).
    struct AllowFirstOption;

    #[async_trait]
    impl ferryx_hub_engine::supervisor::session_tools::AnswerGate for AllowFirstOption {
        async fn allow(
            &self,
            _session: &ferryx_hub_engine::supervisor::panel_contract::FleetSession,
            _prompt: &ferryx_hub_engine::supervisor::panel_contract::PendingPrompt,
            option_index: usize,
        ) -> std::result::Result<(), String> {
            (option_index == 0)
                .then_some(())
                .ok_or_else(|| "only option 0 is allowed here".to_owned())
        }
    }

    struct OneFleet;

    #[async_trait]
    impl ferryx_hub_engine::supervisor::session_tools::FleetSource for OneFleet {
        async fn list(&self) -> Result<Vec<ferryx_hub_engine::supervisor::panel_contract::FleetSession>> {
            Ok(vec![ferryx_hub_engine::supervisor::panel_contract::FleetSession {
                session_ref: session(),
                host_id: "mac".into(),
                host_label: "This Mac".into(),
                title: "task".into(),
                cwd: "/work".into(),
                agent: "claude".into(),
                state: "blocked".into(),
                state_source: "provider".into(),
                screen_readable: true,
                event_sequence: None,
                fault_id: None,
                fault_at_ms: None,
                agent_reported_at_ms: None,
                output_at_ms: None,
                screen_working: None,
                state_since_ms: None,
                screen_changed_at_ms: None,
                pending_prompt: Some(ferryx_hub_engine::supervisor::panel_contract::PendingPrompt {
                    origin: ferryx_hub_engine::supervisor::panel_contract::PromptOrigin::Screen,
                    replace_key: None,
                    blocking: false,
                    secret_meta: None,
                    prompt_id: "p1".into(),
                    kind: "approval".into(),
                    question: "Run the unit tests?".into(),
                    command: None,
                    options: vec!["Allow".into(), "Deny".into()],
                    screen_revision: None,
                }),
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
            }])
        }
    }

    #[tokio::test]
    async fn the_answer_tool_refuses_a_missing_revision_through_the_real_control() {
        let recording = Arc::new(RecordingControl::default());
        let tools = ferryx_hub_engine::supervisor::session_tools::SessionTools::new(
            Arc::new(AgentSessionControl::new(recording.clone())),
            Arc::new(OneFleet),
        )
        .with_gate(Arc::new(AllowFirstOption));
        let call =
            |revision: Option<&str>| ferryx_hub_engine::supervisor::work_call::WorkToolCall::AnswerPrompt {
                session_ref: session(),
                prompt_id: "p1".into(),
                screen_revision: revision.map(str::to_owned),
                option_index: 0,
            };
        let refused = tools.execute(call(None)).await.unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_SESSION_FAILED");
        assert!(
            refused.message.contains(MISSING_SCREEN_REVISION),
            "{}",
            refused.message
        );
        assert!(recording.ops().is_empty(), "nothing reached agent control");
        tools.execute(call(Some("r1"))).await.unwrap();
        assert_eq!(recording.ops().len(), 1);
    }
