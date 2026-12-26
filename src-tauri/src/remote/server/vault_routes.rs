//! Vault requests from paired machines that use this machine's vault.

use super::*;
use crate::vault::holder::{serve, VaultUseRequest, VAULT_USE_MAX_REQUEST_BYTES};

fn refuse(status: axum::http::StatusCode, code: &str) -> Refusal {
    Refusal::from(machine_error(status, code))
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
    let trimmed = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let machine_id = trimmed(&device.account_machine_id).unwrap_or_else(|| device.id.clone());
    let attach_key = trimmed(&device.attach_public_key);
    let reply = serve(&broker, &machine_id, attach_key.as_deref(), request).await;
    Ok(axum::Json(reply).into_response())
}
