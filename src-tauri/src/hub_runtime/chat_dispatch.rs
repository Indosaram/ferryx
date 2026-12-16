//! Owning lane: lane 5 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement:
//! - [`handle`]: the one daemon entry point of every chat op (desktop IPC through
//!   `DaemonRequest::SupervisorChatV1`, the phone's device routes in
//!   `remote/supervisor_chat_api.rs`). Holder or unleased: [`GenerationChatBackend`]. Standby:
//!   memory ops to the local `MemoryBackend`, outbox ops to `chat_outbox`, everything else to the
//!   holder through `HolderChannel` as `HolderCall::Chat`; a `sendTurn` that cannot reach it is
//!   queued in `chat_outbox` and answered `DeferredTurn::Queued`.
//! - [`GenerationChatBackend`]: `ferryx_hub::supervisor_chat::ops::run_op` on the running
//!   generation's pool with the memory store that generation was handed.
//!
//! The signatures here are frozen by Task 1 (`daemon/server.rs` and lane 6 call them); the
//! bodies answer `NOT_IMPLEMENTED` until lane 5 lands.
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{not_implemented, ChatCaller, ChatOp};
use serde_json::Value;

use super::chat_seams::ChatBackend;
use crate::remote::state::RemoteGatewayState;

/// Runs (or forwards, or queues) one chat op for `caller`.
pub(crate) async fn handle(
    state: &Arc<RemoteGatewayState>,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    let _ = (state, caller);
    Err(not_implemented(&format!("supervisor chat {}", op.name())))
}

/// [`ChatBackend`] on this daemon's running hub generation.
pub(crate) struct GenerationChatBackend;

#[async_trait]
impl ChatBackend for GenerationChatBackend {
    async fn run(&self, op: ChatOp, caller: ChatCaller) -> Result<Value, RequestFailure> {
        let _ = caller;
        Err(not_implemented(&format!("supervisor chat {}", op.name())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_contract_stub_answers_not_implemented() {
        let failure = GenerationChatBackend
            .run(ChatOp::ListHarnesses {}, ChatCaller::Owner)
            .await
            .unwrap_err();
        assert_eq!(
            failure.code,
            ferryx_hub::supervisor_chat::ops::NOT_IMPLEMENTED
        );
        assert_eq!(failure.status, 501);
    }
}
