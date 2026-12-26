//! The work tools a supervisor turn in a messenger conversation calls.
use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use super::adapter::{ScopeOwner, ADAPTERS};
use crate::supervisor::app_work::{AppWorkTools, OwnerChannel};
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::session_tools::SessionTools;
use crate::supervisor::work_call::{
    WorkToolCall, WorkToolHandler, WorkToolRejection, WorkToolRequest,
};

/// What a forwarded (quoted) turn may call: reading and status. Starting work, answering a
/// prompt, typing into or stopping a session are the owner's own decisions.
fn forwarded_allows(call: &WorkToolCall) -> bool {
    matches!(
        call,
        WorkToolCall::Status { .. } | WorkToolCall::ListSessions | WorkToolCall::ReadSession { .. }
    )
}

/// The typed work tools of every messenger's owner conversations. A request of a scope a
/// messenger owns ([`crate::chat::adapter::ChannelAdapter::scope_owner`]) is answered by the
/// app's handler on that chat's channel ([`AppWorkTools`]): the same scope-to-actor path as the
/// app and the hub's own events, acting only for the live owner turn the request carries. Every
/// other scope is refused.
pub struct ChatWorkTools {
    pub(crate) pool: SqlitePool,
    /// The hub generation the tools act in (its turns and its admissions).
    pub(crate) runtime: Arc<crate::supervisor::SupervisorRuntime>,
    sessions: Option<Arc<SessionTools>>,
}

impl ChatWorkTools {
    pub fn new(pool: SqlitePool, runtime: Arc<crate::supervisor::SupervisorRuntime>) -> Self {
        Self {
            pool,
            runtime,
            sessions: None,
        }
    }

    /// Serves the session tools (list, read, answer, send, stop) too.
    pub fn with_sessions(mut self, sessions: Arc<SessionTools>) -> Self {
        self.sessions = Some(sessions);
        self
    }
}

#[async_trait]
impl WorkToolHandler for ChatWorkTools {
    async fn handle(
        &self,
        request: WorkToolRequest,
    ) -> std::result::Result<Value, WorkToolRejection> {
        let refused = || {
            WorkToolRejection::new(
                "SUPERVISOR_WORK_SCOPE",
                "no authenticated owner message is in flight for this conversation turn",
            )
        };
        let Some((adapter, owner)) = ADAPTERS.iter().find_map(|adapter| {
            adapter
                .scope_owner(&request.scope)
                .map(|owner| (adapter, owner))
        }) else {
            return Err(refused());
        };
        let channel = match owner {
            ScopeOwner::Chat => OwnerChannel {
                channel_key: Cow::Owned(request.scope.channel_key.clone()),
                adapter: adapter.provider(),
                owner_authored: true,
            },
            // The scope names a thread, so only its live turn names the channel.
            ScopeOwner::LiveTurn => {
                let live = crate::supervisor::app_work::live_turn_channel(
                    self.runtime.turns(),
                    request.turn,
                )
                .filter(|live| live.channel_key == request.scope.channel_key);
                match live {
                    Some(live) => {
                        let mut tools =
                            AppWorkTools::on(self.pool.clone(), Arc::clone(&self.runtime), live);
                        if let Some(sessions) = &self.sessions {
                            tools = tools.with_sessions(sessions.clone());
                        }
                        return tools.handle(request).await;
                    }
                    None => return Err(refused()),
                }
            }
        };
        // The live turn says whether this is the owner's own message or one he forwarded.
        let channel =
            crate::supervisor::app_work::live_turn_channel(self.runtime.turns(), request.turn)
                .filter(|live| live.channel_key == channel.channel_key)
                .unwrap_or(channel);
        if !channel.owner_authored && !forwarded_allows(&request.call) {
            return Err(WorkToolRejection::new(
                "SUPERVISOR_WORK_SCOPE",
                "a forwarded message is quoted text from someone else: it can read and report \
                 status, not start, hand over, pause, resume or answer anything",
            ));
        }
        let mut tools = AppWorkTools::on(self.pool.clone(), Arc::clone(&self.runtime), channel);
        if let Some(sessions) = &self.sessions {
            tools = tools.with_sessions(sessions.clone());
        }
        tools.handle(request).await
    }

    async fn finish_turn(&self, scope: &ConversationScope, turn: u64) {
        let live =
            crate::supervisor::app_work::live_turn_channel(self.runtime.turns(), Some(turn));
        if let Some(channel) = live.filter(|live| live.channel_key == scope.channel_key) {
            AppWorkTools::on(self.pool.clone(), Arc::clone(&self.runtime), channel)
                .finish_turn(scope, turn)
                .await;
        }
    }
}
