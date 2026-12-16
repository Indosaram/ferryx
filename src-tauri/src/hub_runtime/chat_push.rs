//! Owning lane: lane 12 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement the
//! generation-scoped push forwarder modelled on `RemoteGatewayState::spawn_goal_report_push`: one
//! notification per completed assistant turn whose user turn came from another device or the
//! outbox, opening `ferryx_hub::supervisor::push_policy::supervisor_chat_deep_link(thread_id)`.
//! Only the holder runs a generation, so a standby never sends a duplicate.
//!
//! [`spawn`] is called once per generation (`generation::chat_runtime_on_generation_open`); its
//! signature is frozen by Task 1. Until lane 12 lands it sends nothing.
use std::sync::Arc;

use crate::remote::state::RemoteGatewayState;

/// Starts the generation's chat push forwarder; it ends with the generation's tasks.
pub(crate) fn spawn(
    state: &Arc<RemoteGatewayState>,
    supervisor: &ferryx_hub::supervisor::SupervisorRuntime,
) -> tokio::task::JoinHandle<()> {
    let _ = (state, supervisor);
    tokio::spawn(async {})
}
