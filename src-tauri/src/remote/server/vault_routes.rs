//! Vault requests from paired machines that use this machine's vault.

use super::*;
use crate::vault::holder::{serve, VaultUseRequest, VAULT_USE_MAX_REQUEST_BYTES};

fn refuse(status: axum::http::StatusCode, code: &str) -> Refusal {
    Refusal::from(machine_error(status, code))
}

fn trimmed(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The id that names a paired machine in vault principals.
fn vault_machine_id(device: &DeviceInfo) -> &str {
    trimmed(&device.account_machine_id).unwrap_or(&device.id)
}

/// `POST /api/v1/vault/use`: authorizes and performs one operation for a paired machine.
///
/// A broker refusal is a normal 200 reply with an error code. HTTP errors mean the machine or the
/// request never reached the broker.
pub(super) async fn vault_use(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(refuse(
            axum::http::StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
        ));
    }
    let request: VaultUseRequest =
        crate::remote::machine_protocol::decode_json(&body, VAULT_USE_MAX_REQUEST_BYTES)
            .map_err(|_| refuse(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let broker = match state.vault_broker() {
        Some(slot) => slot.broker().await,
        None => None,
    }
    .ok_or_else(|| {
        refuse(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        )
    })?;
    let attach_key = trimmed(&device.attach_public_key);
    let reply = serve(&broker, vault_machine_id(&device), attach_key, request).await;
    Ok(axum::Json(reply).into_response())
}

/// Body cap for an answer: one signed attestation and at most one item.
pub(super) const VAULT_ANSWER_MAX_BYTES: usize = 128 * 1024;

/// A phone's answer to one pending approval.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VaultAnswer {
    approval_id: uuid::Uuid,
    /// Absent to refuse the request, which needs no signature.
    #[serde(default)]
    attestation: Option<keyferryx_core::service::RemoteAttestation>,
    /// The exact signed text of the item that answers a needed secret.
    #[serde(default)]
    item: Option<String>,
}

/// The broker, for a paired device that may control this machine.
async fn approver_broker(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<
    (
        Arc<crate::vault::VaultBrokerSlot>,
        Arc<keyferryx_core::service::Broker>,
    ),
    Refusal,
> {
    let device = authenticate_machine_request_async(state, headers)
        .await
        .map_err(Refusal)?;
    if device.permission != DevicePermission::Control {
        return Err(refuse(
            axum::http::StatusCode::FORBIDDEN,
            "CONTROL_REQUIRED",
        ));
    }
    let slot = state.vault_broker();
    let broker = match &slot {
        Some(slot) => slot.broker().await,
        None => None,
    };
    slot.zip(broker).ok_or_else(|| {
        refuse(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "BROKER_UNAVAILABLE",
        )
    })
}

fn owner_refusal(error: crate::vault::owner_ipc::OwnerError) -> Refusal {
    let (_, code, _) = error.to_daemon_error();
    refuse(
        axum::http::StatusCode::CONFLICT,
        code.as_deref().unwrap_or("BROKER_UNAVAILABLE"),
    )
}

/// `GET /api/v1/vault/approvals`: pending approvals, item names and accepted approver ids.
///
/// Each approval is sent as the exact text its digest covers, so a phone signs what it shows.
pub(super) async fn vault_approvals(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let (_, broker) = approver_broker(&state, &headers).await?;
    let machines: Vec<_> = state
        .auth_manager
        .list_devices()
        .iter()
        .filter(|device| device.access_scope == DeviceAccessScope::Machine)
        .map(|device| serde_json::json!({ "id": vault_machine_id(device), "name": device.name }))
        .collect();
    let listing = crate::ipc::run_blocking(move || {
        let read = || -> Result<serde_json::Value, keyferryx_core::service::BrokerError> {
            let approvals = broker
                .owner_approvals_list()?
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?;
            let items: Vec<_> = broker
                .owner_items_list()?
                .into_iter()
                .map(|item| serde_json::json!({ "id": item.id, "title": item.title }))
                .collect();
            let approvers: Vec<_> = broker
                .owner_approvers_list()?
                .into_iter()
                .map(|approver| approver.id)
                .collect();
            Ok(serde_json::json!({
                "approvals": approvals,
                "items": items,
                "machines": machines,
                "approvers": approvers,
            }))
        };
        Ok(read())
    })
    .await
    .map_err(|_| {
        refuse(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "BROKER_UNAVAILABLE",
        )
    })?
    .map_err(|error| owner_refusal(crate::vault::approvers::broker_error(&error)))?;
    Ok(axum::Json(listing).into_response())
}

/// `POST /api/v1/vault/approvals/answer`: refuses, approves or fulfills one pending approval.
pub(super) async fn vault_answer(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let (_, broker) = approver_broker(&state, &headers).await?;
    let answer: VaultAnswer =
        crate::remote::machine_protocol::decode_json(&body, VAULT_ANSWER_MAX_BYTES)
            .map_err(|_| refuse(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let id = answer.approval_id;
    let result = match (answer.attestation, answer.item) {
        (None, None) => match broker.owner_decide(id, false, None, false).await {
            // The broker reports the refusal it just applied as an error.
            Err(keyferryx_core::service::BrokerError::Rejected { .. }) => Ok(()),
            other => other,
        },
        (Some(attestation), None) => {
            broker
                .owner_decide_attested(id, attestation.request_digest, &attestation)
                .await
        }
        (Some(attestation), Some(item)) => {
            let item = zeroize::Zeroizing::new(item);
            broker
                .owner_need_fulfill_attested(id, &item, &attestation)
                .map(|_| crate::vault::auto_sync::local_change())
        }
        (None, Some(_)) => {
            return Err(refuse(
                axum::http::StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
            ))
        }
    };
    result.map_err(|error| owner_refusal(crate::vault::approvers::broker_error(&error)))?;
    Ok(axum::Json(serde_json::json!({ "ok": true })).into_response())
}

/// `POST /api/v1/vault/approver`: asks the owner to accept this phone as an approver.
pub(super) async fn vault_approver_request(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let (slot, _) = approver_broker(&state, &headers).await?;
    let request: crate::vault::approvers::ApproverRequest =
        crate::remote::machine_protocol::decode_json(&body, VAULT_ANSWER_MAX_BYTES)
            .map_err(|_| refuse(axum::http::StatusCode::BAD_REQUEST, "INVALID_REQUEST"))?;
    let code = request.code();
    slot.request_approver(request)
        .map_err(|error| owner_refusal(error.into()))?;
    Ok(axum::Json(serde_json::json!({ "code": code })).into_response())
}
