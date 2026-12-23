//! `POST /api/v1/supervisor/peer/chat` on the lease holder: one `ChatOp` from a standby of the
//! same account, run on this machine's hub as `ChatCaller::PeerMachine(machineId)` and never
//! forwarded again, so a request cannot bounce between machines.
//!
//! Admission is the same-account machine rule of `supervisor/peer/converse`
//! ([`agent_control_service::http_machine_peer_async`]): an enrolled machine of this account is
//! served with the agent-control switch off unless the owner excluded it; any other device
//! follows the switch. A view-only device may read but not send or create. A daemon on standby
//! answers `SUPERVISOR_STANDBY` naming its holder. Memory ops are served for the hosted bot
//! (D18); the outbox is each machine's own, so it is not served here.
//!
//! End-to-end transport is enforced on both sides: the standby's paired client sends
//! `Operation::SupervisorPeerChat` only over the attach channel (`e2e_only`), and the relay
//! never proxies the route in plaintext (`relay_server::E2E_ONLY_ROUTES`). A `sendTurn` answers
//! once the harness turn ends (up to 600 s); the standby's request budget is that plus a margin,
//! and nothing here cuts a running turn short.
use super::*;

use crate::hub_runtime::chat_dispatch::GenerationChatBackend;
use crate::hub_runtime::chat_seams::ChatBackend;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp};

/// The caller's machine: the one the account vouched for, else the device's installation.
async fn admit(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
    mutation: bool,
    supervisor_id: Option<&str>,
    invalid_bot: bool,
) -> Result<String, Response> {
    let device = agent_control_service::http_machine_peer_async(state, headers, mutation)
        .await
        .map_err(|response| *response)?;
    if invalid_bot {
        return Err(reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "supervisorId must be a string",
        ));
    }
    if let Err(failure) = crate::hub_runtime::require_hosted_bot_async(
        Some(state),
        supervisor_id,
        crate::hub_runtime::AbsentBot::Default,
    )
    .await
    {
        return Err(supervisor_api::service_refusal(&failure));
    }
    if let Some(refusal) = crate::hub_runtime::standby_refusal() {
        return Err(supervisor_api::service_refusal(&refusal));
    }
    Ok(device
        .account_machine_id
        .or(device.installation_id)
        .unwrap_or(device.id))
}

/// `POST /api/v1/supervisor/peer/chat`.
pub(crate) async fn http_peer_chat(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let mut parsed_value = serde_json::from_slice::<serde_json::Value>(&body).ok();
    let (supervisor_id, invalid_bot) = match parsed_value.as_mut() {
        Some(value) => match supervisor_api::extract_supervisor_id_opt(value) {
            Ok(id) => (id, false),
            Err(()) => (None, true),
        },
        None => (None, false),
    };
    let op = parsed_value.and_then(|value| serde_json::from_value::<ChatOp>(value).ok());
    // An unreadable body is admitted as a write, so it is never answered before the caller is.
    let mutation = op.as_ref().is_none_or(ChatOp::mutates);
    let machine_id = match admit(
        &state,
        &headers,
        mutation,
        supervisor_id.as_deref(),
        invalid_bot,
    )
    .await
    {
        Ok(machine_id) => machine_id,
        Err(response) => return response,
    };
    let Some(op) = op else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be one supervisor chat op {op, ...}",
        );
    };
    run_for_peer(&GenerationChatBackend, machine_id, op).await
}

/// Runs `op` on `backend` as the peer machine `machine_id`. Memory ops are allowed for the
/// hosted bot (D18); outbox ops stay machine-local (`INVALID_REQUEST`).
pub(crate) async fn run_for_peer(
    backend: &dyn ChatBackend,
    machine_id: String,
    op: ChatOp,
) -> Response {
    if op.is_outbox() {
        return supervisor_api::service_refusal(
            &ferryx_hub::supervisor::request::RequestFailure::new(
                "INVALID_REQUEST",
                format!(
                    "{} is answered on each machine, never through supervisor/peer/chat",
                    op.name()
                ),
            ),
        );
    }
    tracing::info!(%machine_id, op = op.name(), "supervisor peer chat");
    match backend.run(op, ChatCaller::PeerMachine(machine_id)).await {
        Ok(value) => supervisor_api::no_store(value),
        Err(failure) => supervisor_api::service_refusal(&failure),
    }
}

/// `POST /api/v1/supervisor/peer/chat-attachment`: stages one attachment sent by a standby
/// machine of the same account on the lease holder, returning its verified `AttachmentRef`.
pub(crate) async fn http_peer_chat_attachment(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let mut parsed_value = serde_json::from_slice::<serde_json::Value>(&body).ok();
    let (supervisor_id, invalid_bot) = match parsed_value.as_mut() {
        Some(value) => match supervisor_api::extract_supervisor_id_opt(value) {
            Ok(id) => (id, false),
            Err(()) => (None, true),
        },
        None => (None, false),
    };
    let machine_id = match admit(
        &state,
        &headers,
        true,
        supervisor_id.as_deref(),
        invalid_bot,
    )
    .await
    {
        Ok(machine_id) => machine_id,
        Err(response) => return response,
    };
    let Some(request) = parsed_value.and_then(|value| {
        serde_json::from_value::<crate::hub_runtime::chat_attachments::StageAttachmentRequest>(
            value,
        )
        .ok()
    }) else {
        return reference_chat_error(
            ScopeErrorCode::InvalidRequest,
            "the body must be {name, mediaType, data, ...}",
        );
    };
    tracing::info!(%machine_id, name = %request.name, "supervisor peer chat attachment");
    match crate::hub_runtime::chat_attachments::stage_attachment(request).await {
        Ok(receipt) => match serde_json::to_value(receipt) {
            Ok(value) => supervisor_api::no_store(value),
            Err(error) => crate::remote::server::machine_error_with_details(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                &format!("failed to serialize attachment receipt: {error}"),
                serde_json::Map::new(),
            ),
        },
        Err(error) => supervisor_chat_api::attachment_error_response(&error),
    }
}

#[cfg(test)]
#[path = "supervisor_chat_peer_api_tests.rs"]
mod tests;
