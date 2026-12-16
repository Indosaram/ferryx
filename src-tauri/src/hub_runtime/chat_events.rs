//! Owning lane: lane 5 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement the
//! generation-scoped forwarder of `ferryx_hub::supervisor_chat::chat_bus()`: every change goes
//! out as `ops::ChatEvent` on the desktop event `ops::SUPERVISOR_CHAT_EVENT` and as the
//! `/api/v1/events` frame `{type: ops::SUPERVISOR_CHAT_FRAME, payload}`; prompt bodies on that
//! socket follow `machine_peer_permitted`. A standby's `holder_events` relays the holder's frames.
//!
//! [`spawn`] is called once per generation (`generation::chat_runtime_on_generation_open`); its
//! signature is frozen by Task 1. Until lane 5 lands it forwards nothing.
use std::sync::Arc;

use crate::remote::state::RemoteGatewayState;

/// Starts the generation's chat event forwarder; it ends with the generation's tasks.
pub(crate) fn spawn(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = state;
    })
}
