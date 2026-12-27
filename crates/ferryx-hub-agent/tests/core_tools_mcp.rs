use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferryx_hub_agent::mcp::{dispatch_core, OwnerRoute};
use ferryx_hub_core::request_failure::RequestFailure;
use ferryx_hub_engine::supervisor::core_tools::*;
use ferryx_hub_engine::supervisor::scope::ConversationScope;
use ferryx_hub_engine::supervisor::work_call::{
    WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};
use ferryx_hub_engine::supervisor::work_router::{WorkScopeKind, WorkToolRouter};
use serde_json::{json, Value};

#[derive(Default)]
struct Recording(Mutex<Vec<WorkToolRequest>>);

    #[async_trait]
    impl WorkToolHandler for Recording {
        async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            self.0.lock().expect("lock").push(request);
            Ok(json!({}))
        }
    }

    struct Route(Arc<Registry>);

    #[async_trait]
    impl OwnerRoute for Route {
        async fn forward(&self, envelope: Value) -> Result<Value, RequestFailure> {
            self.0
                .dispatch(&envelope[ENVELOPE_KEY])
                .await
                .map(|answer| answer.value)
        }
    }

    fn hub_with_app_tools() -> (Arc<Registry>, Arc<Recording>) {
        let recording = Arc::new(Recording::default());
        let mut router = WorkToolRouter::default();
        router.register(WorkScopeKind::App, recording.clone());
        let registry = Arc::new(Registry::default());
        registry.install(Arc::new(router));
        (registry, recording)
    }

    fn thread(registry: &Registry, scope: &ConversationScope, turn: u64) -> String {
        let credential = new_credential();
        registry.bind(&credential, scope, "harness-nobody-knows");
        registry.begin_turn(scope, turn, Grants::All);
        credential
    }

    fn app() -> ConversationScope {
        ferryx_hub_engine::supervisor::app_work::app_scope()
    }

    async fn call(registry: &Arc<Registry>, credential: &str, name: &str, args: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}});
        dispatch_core(&Route(registry.clone()), credential, &request).await
    }

    #[tokio::test]
    async fn an_unseen_harness_submits_work_and_stops_a_session() {
        let (registry, recording) = hub_with_app_tools();
        let credential = thread(&registry, &app(), 7);
        let submitted = call(
            &registry,
            &credential,
            "supervisor_submit",
            json!({"title": "t", "requirements": ["r"], "actor": "someone-else"}),
        )
        .await;
        assert!(submitted.get("error").is_none(), "{submitted}");
        let stopped = call(
            &registry,
            &credential,
            "supervisor_stop_session",
            json!({"sessionRef": "local:s"}),
        )
        .await;
        assert!(stopped.get("error").is_none(), "{stopped}");
        let seen = recording.0.lock().expect("lock");
        assert!(matches!(seen[0].call, WorkToolCall::Submit { .. }));
        assert!(matches!(seen[1].call, WorkToolCall::StopSession { .. }));
        assert_eq!((seen[0].turn, &seen[0].scope), (Some(7), &app()));
    }

    #[tokio::test]
    async fn a_credential_acts_only_during_its_conversations_turn() {
        let (registry, recording) = hub_with_app_tools();
        let status =
            |credential: &str| json!({"credential": credential, "tool": "supervisor_status"});
        let credential = thread(&registry, &app(), 7);
        registry.end_turn(7);
        let between = registry.dispatch(&status(&credential)).await;
        assert_eq!(between.expect_err("between turns").code, "UNAUTHORIZED");
        registry.begin_turn(&app(), 8, Grants::All);
        registry
            .dispatch(&status(&credential))
            .await
            .expect("next turn");
        let replaced = thread(&registry, &app(), 9);
        let other_hub = thread(&Registry::default(), &app(), 9);
        for stale in [credential.as_str(), other_hub.as_str(), ""] {
            let refused = registry.dispatch(&status(stale)).await;
            assert_eq!(refused.expect_err("refused").code, "UNAUTHORIZED");
        }
        registry
            .dispatch(&status(&replaced))
            .await
            .expect("new thread");
        recording.0.lock().expect("lock").clear();
        let system = ferryx_hub_engine::supervisor::system_work::system_scope();
        let other_scope = thread(&registry, &system, 10);
        let refused = registry.dispatch(&status(&other_scope)).await;
        assert_eq!(refused.expect_err("scope").code, "SUPERVISOR_WORK_SCOPE");
        assert!(recording.0.lock().expect("lock").is_empty());
    }
