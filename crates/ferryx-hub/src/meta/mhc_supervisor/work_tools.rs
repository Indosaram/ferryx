//! Explicit scope ownership for work tools. Routing never grants authority: each selected
//! handler still validates the authenticated turn and its existing channel restrictions.
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use super::{ConversationScope, WorkToolHandler, WorkToolRejection, WorkToolRequest};

/// The hub-resolved conversation kind that owns a work-tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkScopeKind {
    App,
    System,
    /// The project assistant's wakes and briefs
    /// ([`crate::supervisor::assistant::assistant_scope`]).
    Assistant,
    Telegram,
    Discord,
    Slack,
    SupervisorChat,
}

impl WorkScopeKind {
    /// Uses the same scope identities as the channel handlers, never model tool arguments.
    fn of(scope: &ConversationScope) -> Option<Self> {
        if *scope == crate::supervisor::app_work::app_scope() {
            Some(Self::App)
        } else if *scope == crate::supervisor::system_work::system_scope() {
            Some(Self::System)
        } else if *scope == crate::supervisor::assistant::assistant_scope() {
            Some(Self::Assistant)
        } else if crate::chat::telegram::channel_of_scope(scope).is_some() {
            Some(Self::Telegram)
        } else if crate::chat::discord_supervisor::channel_of_scope(scope).is_some() {
            Some(Self::Discord)
        } else if scope.channel_key.starts_with("slack:") {
            Some(Self::Slack)
        } else if scope.channel_key.starts_with("chat:") {
            Some(Self::SupervisorChat)
        } else {
            None
        }
    }
}

/// Routes to exactly one registered handler. Unregistered and unknown scopes are refused;
/// a selected handler's rejection is returned unchanged, never offered to another handler.
#[derive(Default)]
pub struct WorkToolRouter {
    handlers: HashMap<WorkScopeKind, Arc<dyn WorkToolHandler>>,
}

impl WorkToolRouter {
    pub fn register(&mut self, kind: WorkScopeKind, handler: Arc<dyn WorkToolHandler>) {
        self.handlers.insert(kind, handler);
    }
}

#[async_trait]
impl WorkToolHandler for WorkToolRouter {
    async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
        let handler = WorkScopeKind::of(&request.scope).and_then(|kind| self.handlers.get(&kind));
        match handler {
            Some(handler) => handler.handle(request).await,
            None => Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_SCOPE",
                "no work handler is registered for this conversation scope",
            )),
        }
    }

    async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        if let Some(handler) = WorkScopeKind::of(scope).and_then(|kind| self.handlers.get(&kind)) {
            handler.finish_turn(scope, turn).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::meta::mhc_supervisor::WorkToolCall;

    #[derive(Default)]
    struct RecordingHandler(
        Mutex<Vec<WorkToolRequest>>,
        Mutex<Vec<(ConversationScope, u64)>>,
    );

    #[async_trait]
    impl WorkToolHandler for RecordingHandler {
        async fn handle(&self, request: WorkToolRequest) -> Result<Value, WorkToolRejection> {
            self.0.lock().unwrap().push(request);
            Ok(json!({ "routed": true }))
        }

        async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
            self.1.lock().unwrap().push((scope.clone(), turn));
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
            (WorkScopeKind::App, crate::supervisor::app_work::app_scope()),
            (
                WorkScopeKind::System,
                crate::supervisor::system_work::system_scope(),
            ),
            (
                WorkScopeKind::Assistant,
                crate::supervisor::assistant::assistant_scope(),
            ),
            (WorkScopeKind::Telegram, crate::chat::telegram::scope("123")),
            (
                WorkScopeKind::Discord,
                crate::chat::discord_supervisor::scope("456"),
            ),
            (
                WorkScopeKind::Slack,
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
            router.finish_turn(scope, 42).await;
            for (kind, handler) in handlers {
                let calls = handler.0.lock().unwrap();
                let finished = handler.1.lock().unwrap();
                if kind == *selected {
                    assert_eq!(*calls, vec![expected.clone()]);
                    assert_eq!(*finished, vec![(scope.clone(), 42)]);
                } else {
                    assert!(calls.is_empty(), "{kind:?} handled {selected:?}");
                    assert!(finished.is_empty(), "{kind:?} finished {selected:?}");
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
            crate::supervisor::system_work::system_scope(),
            crate::supervisor::assistant::assistant_scope(),
            crate::chat::telegram::scope("123"),
            crate::chat::discord_supervisor::scope("456"),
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
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::ensure_identity(&pool, "desktop:router-test")
            .await
            .unwrap();
        let mut router = WorkToolRouter::default();
        router.register(
            WorkScopeKind::App,
            Arc::new(crate::supervisor::app_work::AppWorkTools::new(
                pool.clone(),
                crate::supervisor::SupervisorRuntime::of_test_thread(),
            )),
        );
        router.register(
            WorkScopeKind::System,
            Arc::new(crate::supervisor::system_work::SystemWorkTools::new(
                pool,
                crate::supervisor::SupervisorRuntime::of_test_thread(),
            )),
        );
        for scope in [
            crate::supervisor::app_work::app_scope(),
            crate::supervisor::system_work::system_scope(),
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
}
