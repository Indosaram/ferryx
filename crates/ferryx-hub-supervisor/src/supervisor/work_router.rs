//! Explicit scope ownership for work tools. Routing never grants authority: each selected
//! handler still validates the authenticated turn and its existing channel restrictions.
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use super::work_call::{WorkToolHandler, WorkToolRejection, WorkToolRequest};
use crate::supervisor::scope::ConversationScope;

/// The hub-resolved conversation kind that owns a work-tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkScopeKind {
    App,
    System,
    /// The project assistant's wakes and briefs
    /// ([`crate::supervisor::assistant::assistant_scope`]).
    Assistant,
    /// A messenger's owner conversation ([`crate::chat::adapter::ChannelAdapter::scope_owner`]).
    Chat,
    SupervisorChat,
    /// A long-lived pane session ([`crate::supervisor::pane_tools`]).
    PaneSession,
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
        } else if crate::chat::adapter::adapters()
            .iter()
            .any(|adapter| adapter.scope_owner(scope).is_some())
        {
            Some(Self::Chat)
        } else if scope.channel_key.starts_with("chat:") {
            Some(Self::SupervisorChat)
        } else if crate::supervisor::pane_tools::session_of(scope).is_some() {
            Some(Self::PaneSession)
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
