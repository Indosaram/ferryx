    use std::sync::Mutex;

    use serde_json::json;

    use ferryx_hub_engine::supervisor::work_router::*;
    use std::sync::Arc;
    use ferryx_hub_engine::supervisor::scope::ConversationScope;
    use serde_json::Value;
    use ferryx_hub_engine::supervisor::work_call::WorkToolHandler;
    use ferryx_hub_engine::supervisor::work_call::WorkToolRejection;
    use ferryx_hub_engine::supervisor::work_call::WorkToolRequest;
    use async_trait::async_trait;
    use ferryx_hub_engine::supervisor::work_call::WorkToolCall;

    #[derive(Default)]
    struct RecordingHandler(Mutex<Vec<WorkToolRequest>>);

    #[async_trait]
    impl WorkToolHandler for RecordingHandler {
        async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            self.0.lock().unwrap().push(request);
            Ok(json!({ "routed": true }))
        }
    }

    fn request(scope: ConversationScope) -> WorkToolRequest {
        WorkToolRequest {
            request_id: "route-test".into(),
            scope,
            turn: Some(42),
            engine_corrects: true,
            call: WorkToolCall::ListSessions,
        }
    }

    #[tokio::test]
    async fn each_scope_calls_only_its_registered_handler() {
        let scopes = [
            (WorkScopeKind::App, ferryx_hub_engine::supervisor::app_work::app_scope()),
            (
                WorkScopeKind::System,
                ferryx_hub_engine::supervisor::system_work::system_scope(),
            ),
            (
                WorkScopeKind::Assistant,
                ferryx_hub_engine::supervisor::assistant::assistant_scope(),
            ),
            (
                WorkScopeKind::Chat,
                ConversationScope {
                    project_id: Some("project".into()),
                    channel_key: "slack:T1:UBOT:C1:".into(),
                },
            ),
            (
                WorkScopeKind::SupervisorChat,
                ConversationScope {
                    project_id: None,
                    channel_key: "chat:thr-1".into(),
                },
            ),
        ];
        for (selected, scope) in &scopes {
            let mut router = WorkToolRouter::default();
            let handlers: Vec<_> = scopes
                .iter()
                .map(|(kind, _)| {
                    let handler = Arc::new(RecordingHandler::default());
                    router.register(*kind, handler.clone());
                    (*kind, handler)
                })
                .collect();
            let expected = request(scope.clone());
            assert_eq!(
                router.handle(expected.clone()).await.unwrap(),
                json!({ "routed": true })
            );
            for (kind, handler) in handlers {
                let calls = handler.0.lock().unwrap();
                if kind == *selected {
                    assert_eq!(*calls, vec![expected.clone()]);
                } else {
                    assert!(calls.is_empty(), "{kind:?} handled {selected:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn unknown_and_unregistered_scopes_are_refused() {
        let mut router = WorkToolRouter::default();
        let app = Arc::new(RecordingHandler::default());
        router.register(WorkScopeKind::App, app.clone());
        for scope in [
            ferryx_hub_engine::supervisor::system_work::system_scope(),
            ferryx_hub_engine::supervisor::assistant::assistant_scope(),
            ferryx_hub_engine::chat::telegram::scope("123"),
            ferryx_hub_engine::chat::discord_supervisor::scope("456"),
            ConversationScope {
                project_id: None,
                channel_key: "slack:T1:C1".into(),
            },
            ConversationScope {
                project_id: None,
                channel_key: "unknown:123".into(),
            },
            ConversationScope {
                project_id: None,
                channel_key: "telegram:bad".into(),
            },
            ConversationScope {
                project_id: None,
                channel_key: "discord:".into(),
            },
            ConversationScope {
                project_id: Some("project".into()),
                channel_key: "app".into(),
            },
            ConversationScope {
                project_id: None,
                channel_key: "chat:thr-1".into(),
            },
        ] {
            let refused = router.handle(request(scope)).await.unwrap_err();
            assert_eq!(refused.code, "SUPERVISOR_WORK_SCOPE");
        }
        assert!(app.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn app_and_system_work_without_slack_registration() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        ferryx_hub_engine::supervisor::ensure_identity(&pool, "desktop:router-test")
            .await
            .unwrap();
        let mut router = WorkToolRouter::default();
        router.register(
            WorkScopeKind::App,
            Arc::new(ferryx_hub_engine::supervisor::app_work::AppWorkTools::new(
                pool.clone(),
                ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            )),
        );
        router.register(
            WorkScopeKind::System,
            Arc::new(ferryx_hub_engine::supervisor::system_work::SystemWorkTools::new(
                pool,
                ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
            )),
        );
        for scope in [
            ferryx_hub_engine::supervisor::app_work::app_scope(),
            ferryx_hub_engine::supervisor::system_work::system_scope(),
        ] {
            let mut request = request(scope);
            request.turn = None;
            request.call = WorkToolCall::Status { goal_id: None };
            assert_eq!(
                router.handle(request).await.unwrap(),
                json!({ "outcomes": [] })
            );
        }
    }
