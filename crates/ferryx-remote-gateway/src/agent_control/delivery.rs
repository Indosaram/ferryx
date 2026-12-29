//! Gateway adapter over [`ferryx_agent_control::delivery`] preserving the `&Arc<RemoteGatewayState>`
//! signatures.

use std::sync::Arc;
use std::time::Duration;

pub use ferryx_agent_control::delivery::{
    hub_delivery, hub_delivery_from_reply, input_settle_horizon, observe_deadline, pane_ready,
    pane_verdict, parse_turn_start_ms, turn_start_deadline, wait_until_ready,
    AgentDeliveryBackend, DeliveryReport, GateRefusal, PaneOccupant, PaneVerdict, SendOutcome,
    TypingMode, FOREIGN_INPUT, PANE_READY_WAIT, START_RECEIPT_MISSING,
    TURN_NOT_OBSERVED, TURN_START_DEFAULT_MS, TURN_START_ENV, TURN_START_MAX_MS, TURN_START_MIN_MS,
};

use super::events::AgentEventBus;
use super::AgentControlOp;
use crate::remote::server::agent_control_service;
use crate::remote::RemoteGatewayState;
use crate::scoped_contracts::ScopeError;

pub struct GatewayDeliveryBackend<'a>(pub &'a Arc<RemoteGatewayState>);

#[async_trait::async_trait]
impl AgentDeliveryBackend for GatewayDeliveryBackend<'_> {
    fn agent_events(&self) -> Arc<AgentEventBus> {
        Arc::clone(&self.0.agent_events)
    }

    async fn handle(&self, op: AgentControlOp) -> Result<(), ScopeError> {
        agent_control_service::handle(self.0, op).await.map(|_| ())
    }

    async fn send_text(
        &self,
        session_id: String,
        text: String,
        request_id: Option<String>,
        authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
        mode: TypingMode,
    ) -> Result<(), ScopeError> {
        agent_control_service::send_text(self.0, session_id, text, request_id, authorize, mode)
            .await
            .map(|_| ())
    }
}

/// Send `text` once through the existing Send handler, then wait up to `deadline` for the pane
/// to start a turn. Never retries the send.
pub async fn send_confirmed(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    text: String,
    request_id: String,
    deadline: Duration,
) -> SendOutcome {
    ferryx_agent_control::delivery::send_confirmed(
        &GatewayDeliveryBackend(state),
        session_id,
        text,
        request_id,
        deadline,
    )
    .await
}

/// Type `text` once into `session_id`, then attribute the pane's next turn start to
/// `request_id` only when the cause cannot be anything else.
pub async fn deliver(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    text: String,
    request_id: String,
    deadline: Duration,
    authorize: Option<Arc<dyn Fn() -> Result<(), ScopeError> + Send + Sync>>,
) -> Result<DeliveryReport, ScopeError> {
    ferryx_agent_control::delivery::deliver(
        &GatewayDeliveryBackend(state),
        session_id,
        text,
        request_id,
        deadline,
        authorize,
    )
    .await
}
