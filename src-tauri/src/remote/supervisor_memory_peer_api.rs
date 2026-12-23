//! `POST /api/v1/supervisor/peer/memory-sync` (plan `goat-supervisor-lease-chat-ui` rev 4,
//! lane 7): one `ferryx_hub::sync::MemoryExchangeRequest` from a machine of the same account,
//! answered with a `MemoryExchangeResponse` by the local `MemoryBackend`.
//!
//! Access is the same-account machine rule of `supervisor/peer/*`
//! ([`agent_control_service::http_machine_peer_async`]); the round is recorded under the machine
//! that rule admitted, never the `fromMachineId` the body names. Unlike the other peer routes it
//! is served on **every** lease role and never answers `SUPERVISOR_STANDBY`, so a machine that
//! just lost the lease still hands over its newest rows. End-to-end only: the standby's client
//! marks `Operation::SupervisorPeerMemorySync` `e2e_only` and the relay keeps the route in
//! `relay_server::E2E_ONLY_ROUTES`.
use super::*;

use crate::hub_runtime::chat_seams::MemoryBackend;
use crate::hub_runtime::memory_sync::{emit_memory_changed, StoreMemoryBackend};
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::sync::MemoryExchangeRequest;

/// `POST /api/v1/supervisor/peer/memory-sync`.
pub(crate) async fn http_peer_memory_sync(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    serve_peer_memory_sync(&state, &headers, &body, &StoreMemoryBackend).await
}

/// The route over `backend`: admission, then one exchange round.
pub(crate) async fn serve_peer_memory_sync(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    body: &[u8],
    backend: &dyn MemoryBackend,
) -> Response {
    let device = match agent_control_service::http_machine_peer_async(state, headers, true).await {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let machine_id = device
        .account_machine_id
        .or(device.installation_id)
        .unwrap_or(device.id);
    let mut request: MemoryExchangeRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => {
            return supervisor_api::service_refusal(&RequestFailure::new(
                "INVALID_REQUEST",
                format!("the body must be one memory exchange {{fromMachineId, pushed, pullSince}}: {error}"),
            ))
        }
    };
    let bot = match request.parse_supervisor_id() {
        Ok(bot) => bot,
        Err(error) => {
            return supervisor_api::service_refusal(&RequestFailure::new(
                "INVALID_REQUEST",
                error.to_string(),
            ))
        }
    };
    request.from_machine_id = machine_id;
    tracing::debug!(
        by = %request.from_machine_id,
        supervisor = %bot,
        pushed = request.pushed.len(),
        "supervisor peer memory sync"
    );
    let answer = match backend.apply_exchange(request).await {
        Ok(answer) => answer,
        Err(failure) => return supervisor_api::service_refusal(&failure),
    };
    let applied = answer.applied
        + answer
            .agent_memory
            .as_ref()
            .map_or(0, |agent| agent.applied());
    if applied > 0 {
        emit_memory_changed(state, applied);
    }
    match serde_json::to_value(&answer) {
        Ok(value) => supervisor_api::no_store(value),
        Err(error) => {
            supervisor_api::service_refusal(&RequestFailure::new("INTERNAL", error.to_string()))
        }
    }
}

#[cfg(test)]
#[path = "supervisor_memory_peer_api_tests.rs"]
mod tests;
