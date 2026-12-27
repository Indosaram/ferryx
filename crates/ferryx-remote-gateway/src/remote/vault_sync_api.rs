//! `vaultSyncV1` over the paired-host machine channel.
//!
//! Enrollment and sync are owner decisions, so every route here is gated twice: the caller must
//! hold the machine `Control` scope, and the broker must hold its writer lock. The relay is a
//! dumb pipe for these frames; it never sees a private key and never applies a batch.
//!
//! Two properties are enforced at this boundary rather than by the core types, because they are
//! transport concerns:
//!
//! * **Batch cap.** One `VaultSyncV1` is at most [`MAX_SYNC_BATCH_BYTES`]; a larger body is
//!   refused before it is parsed, so a hostile peer cannot choose the size of an allocation here.
//! * **SAS re-derivation.** The approver recomputes the code from the *stored* pending join and
//!   this host's own identity, then compares it with what the user confirmed. The request carries
//!   only the device id and the code the user read; it cannot supply the keys or nonce the
//!   comparison uses, so a caller cannot choose a pair of inputs that agrees with itself. The
//!   broker re-derives the same code again inside `device.approve`, so neither surface is the
//!   only gate.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;

use super::machine_protocol::{decode_json, DecodeError, ErrorEnvelope, MachineError};
use super::state::RemoteGatewayState;
use super::workspace_api::{authorize_async, failure, response};
use crate::vault::device_sync::{
    normalize_sas, DeviceSyncError, VaultDeviceIntroV1, VaultDeviceJoinV1, VaultSyncV1,
    MAX_SYNC_BATCH_BYTES,
};
use crate::vault::owner_ipc::OwnerError;
use crate::vault::policy_sync::{PolicySyncError, PolicySyncOutcome, MAX_SEALED_POLICY_JSON_BYTES};
use crate::vault::VaultBrokerError;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_vault::account_mailbox_state::SealedVaultPolicyRecord;

/// Body cap for a join or device command: keys and a name, nothing bulkier.
pub const VAULT_JOIN_JSON_MAX_BYTES: usize = 16 * 1024;

/// `{deviceId, sasCode, sasConfirmed}`: the approver's explicit confirmation of the code.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultJoinApproveRequest {
    pub device_id: String,
    /// The six-digit code the user read on both screens. Recomputed and compared, never trusted.
    pub sas_code: String,
    /// Explicit "I compared these codes" acknowledgement. Absent or false refuses the join.
    pub sas_confirmed: bool,
}

/// `{deviceId}`: the device the owner wants revoked.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultDeviceRemoveRequest {
    pub device_id: String,
}

/// `POST /api/v1/vault/join`: records a pending join and returns the host's public keys.
///
/// The host does not return a code. The joiner derives its own from these keys and its own join
/// request, which is what makes "the two screens show the same digits" a real comparison.
pub async fn join(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let request: VaultDeviceJoinV1 = match decode_json(&body, VAULT_JOIN_JSON_MAX_BYTES) {
        Ok(request) => request,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    match owner_call(&state, "device.join", serde_json::json!(request)).await {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/join/approve`: approves a pending join after SAS confirmation.
pub async fn join_approve(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let request: VaultJoinApproveRequest = match decode_json(&body, VAULT_JOIN_JSON_MAX_BYTES) {
        Ok(request) => request,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    if !request.sas_confirmed {
        return sync_failure(
            OwnerError::Broker(VaultBrokerError::DeviceSync(
                DeviceSyncError::SasNotConfirmed,
            )),
            &id,
        );
    }
    match sas_matches(&state, &request.device_id, &request.sas_code).await {
        Ok(true) => {}
        Ok(false) => {
            return sync_failure(
                OwnerError::Broker(VaultBrokerError::DeviceSync(DeviceSyncError::SasMismatch)),
                &id,
            )
        }
        Err(error) => return sync_failure(error, &id),
    }
    match owner_call(
        &state,
        "device.approve",
        serde_json::json!({
            "deviceId": request.device_id,
            "sasConfirmed": request.sas_confirmed,
            "sasCode": request.sas_code,
        }),
    )
    .await
    {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/join/auto`: enrolls the calling paired machine's vault device.
///
/// This is the enrollment that rides on machine pairing: the caller already holds a machine
/// `Control` grant the owner approved when the two machines were paired, so no code is compared and
/// no presence prompt runs (a headless host could not show one). The reply is the same
/// `{hostPubkeys}` as [`join`]; the caller then pulls the snapshot and pushes its own items.
pub async fn join_auto(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let request: VaultDeviceJoinV1 = match decode_json(&body, VAULT_JOIN_JSON_MAX_BYTES) {
        Ok(request) => request,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    let vault = match syncing_vault(&state) {
        Ok(vault) => vault,
        Err(error) => return sync_failure(error, &id),
    };
    match vault.auto_enroll_paired_device(request).await {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// Optional query parameters on causal-aware vault sync GET routes.
///
/// Older peers omit the query parameter and therefore receive the legacy wire shape without
/// capability lists or sealed tombstones (preserving `deny_unknown_fields` compatibility).
#[derive(Debug, Default, serde::Deserialize)]
pub struct VaultCausalQuery {
    #[serde(default)]
    pub causal: Option<String>,
}

impl VaultCausalQuery {
    #[must_use]
    pub fn is_causal(&self) -> bool {
        self.causal
            .as_deref()
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
    }
}

/// Body cap for a device introduction: public keys and names for a bounded number of rows.
pub const VAULT_INTRO_JSON_MAX_BYTES: usize = 128 * 1024;

/// `GET /api/v1/vault/devices/introduction`: this host's signed device registry.
pub async fn devices_introduction(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<axum::extract::Query<VaultCausalQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let causal = query
        .ok()
        .is_some_and(|axum::extract::Query(parsed)| parsed.is_causal());
    match owner_call(
        &state,
        "device.introduction",
        serde_json::json!({ "causal": causal }),
    )
    .await
    {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/devices/introduce`: applies an enrolled peer's signed device registry.
pub async fn devices_introduce(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let intro: VaultDeviceIntroV1 = match decode_json(&body, VAULT_INTRO_JSON_MAX_BYTES) {
        Ok(intro) => intro,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    match owner_call(&state, "device.introduce", serde_json::json!(intro)).await {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/join/reject`: discards the pending join without adding a device.
pub async fn join_reject(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    match owner_call(&state, "device.reject", serde_json::json!({})).await {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/sync/apply`: merges one signed batch from an enrolled peer.
pub async fn sync_apply(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    // Refuse on the raw body first: parsing something that cannot be a legal batch is wasted work
    // and, on a hostile peer, an allocation whose size the sender chooses.
    if body.len() > MAX_SYNC_BATCH_BYTES {
        return sync_failure(
            OwnerError::Broker(VaultBrokerError::DeviceSync(DeviceSyncError::BatchTooLarge)),
            &id,
        );
    }
    let batch: VaultSyncV1 = match decode_json(&body, MAX_SYNC_BATCH_BYTES) {
        Ok(batch) => batch,
        Err(DecodeError::PayloadTooLarge) => {
            return sync_failure(
                OwnerError::Broker(VaultBrokerError::DeviceSync(DeviceSyncError::BatchTooLarge)),
                &id,
            )
        }
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    match owner_call(&state, "device.sync_apply", serde_json::json!(batch)).await {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `GET /api/v1/vault/sync/snapshot`: signed batches of every live item plus tombstones.
pub async fn sync_snapshot(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<axum::extract::Query<VaultCausalQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let causal = query
        .ok()
        .is_some_and(|axum::extract::Query(parsed)| parsed.is_causal());
    match owner_call(
        &state,
        "device.sync_snapshot",
        serde_json::json!({ "causal": causal }),
    )
    .await
    {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/device/remove`: revokes a device and reports what must be rotated.
pub async fn device_remove(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let request: VaultDeviceRemoveRequest = match decode_json(&body, VAULT_JOIN_JSON_MAX_BYTES) {
        Ok(request) => request,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    match owner_call(
        &state,
        "device.remove",
        serde_json::json!({ "deviceId": request.device_id }),
    )
    .await
    {
        Ok(result) => response(200, result),
        Err(error) => sync_failure(error, &id),
    }
}

/// The vault slot, unless this machine uses another machine's vault: it must not receive copies.
fn syncing_vault(
    state: &RemoteGatewayState,
) -> Result<Arc<crate::vault::VaultBrokerSlot>, OwnerError> {
    let vault = state.vault_broker().ok_or(VaultBrokerError::Unavailable)?;
    if vault.has_holder() {
        return Err(OwnerError::Ipc(IpcError::new(
            IpcErrorCode::from_code_str("VAULT_USES_HOLDER"),
            "this machine uses another machine's vault",
        )));
    }
    Ok(vault)
}

/// `GET /api/v1/vault/policy`: returns this vault's signed, age-sealed portable owner policy.
pub async fn policy_get(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let Some(vault) = state.vault_broker() else {
        return sync_failure(OwnerError::Broker(VaultBrokerError::Unavailable), &id);
    };
    match vault.export_sealed_policy().await {
        Ok(policy) => response(200, serde_json::json!({ "policy": policy })),
        Err(error) => policy_sync_failure(error, &id),
    }
}

/// `POST /api/v1/vault/policy`: verifies and applies a peer-signed sealed owner policy through
/// `Broker::apply_synced_policy` (never through `dispatch_owner` or agent sockets).
pub async fn policy_apply(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(code) = authorize_async(&state, &headers).await {
        return failure(&code, &id);
    }
    let record: SealedVaultPolicyRecord = match decode_json(&body, MAX_SEALED_POLICY_JSON_BYTES) {
        Ok(record) => record,
        Err(DecodeError::PayloadTooLarge) => return failure("PAYLOAD_TOO_LARGE", &id),
        Err(DecodeError::InvalidRequest(_)) => return failure("INVALID_REQUEST", &id),
    };
    let Some(vault) = state.vault_broker() else {
        return sync_failure(OwnerError::Broker(VaultBrokerError::Unavailable), &id);
    };
    match vault.apply_sealed_policy(record).await {
        Ok(PolicySyncOutcome::Unchanged) => {
            response(200, serde_json::json!({ "status": "unchanged" }))
        }
        Ok(PolicySyncOutcome::Applied) => response(200, serde_json::json!({ "status": "applied" })),
        Ok(PolicySyncOutcome::Merged(notice)) => response(
            200,
            serde_json::json!({ "status": "merged", "merge": notice }),
        ),
        Err(error) => policy_sync_failure(error, &id),
    }
}

fn policy_sync_failure(error: PolicySyncError, request_id: &str) -> Response {
    let code = error.code().to_owned();
    let (status, retryable) = match &error {
        PolicySyncError::BrokerUnavailable => (axum::http::StatusCode::SERVICE_UNAVAILABLE, true),
        PolicySyncError::UntrustedSigner { .. } | PolicySyncError::InvalidSignature { .. } => {
            (axum::http::StatusCode::FORBIDDEN, false)
        }
        _ => (axum::http::StatusCode::BAD_REQUEST, false),
    };
    let envelope = ErrorEnvelope {
        error: MachineError {
            message: error.plain_message().to_owned(),
            code,
            retryable,
            request_id: request_id.to_owned(),
            details: serde_json::Map::new(),
        },
    };
    (status, Json(envelope)).into_response()
}

/// Runs one owner operation through the daemon's `VaultOwnerV1` surface.
async fn owner_call(
    state: &RemoteGatewayState,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, OwnerError> {
    syncing_vault(state)?
        .owner(
            uuid::Uuid::new_v4().to_string(),
            serde_json::json!({ "method": method, "params": params }),
        )
        .await
}

/// Maps an owner failure onto the machine error envelope, keeping the stable wire code.
fn sync_failure(error: OwnerError, request_id: &str) -> Response {
    let (code, status, retryable): (String, axum::http::StatusCode, bool) = match &error {
        OwnerError::Broker(VaultBrokerError::DeviceSync(device)) => (
            device.code().to_owned(),
            axum::http::StatusCode::BAD_REQUEST,
            false,
        ),
        OwnerError::Broker(VaultBrokerError::Busy) => (
            VaultBrokerError::Busy.code().to_owned(),
            axum::http::StatusCode::CONFLICT,
            true,
        ),
        OwnerError::Broker(VaultBrokerError::Unavailable) => (
            VaultBrokerError::Unavailable.code().to_owned(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            true,
        ),
        OwnerError::Broker(VaultBrokerError::KeychainUnavailable) => (
            VaultBrokerError::KeychainUnavailable.code().to_owned(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            false,
        ),
        OwnerError::Ipc(ipc) => (
            ipc.code.to_string(),
            axum::http::StatusCode::BAD_REQUEST,
            false,
        ),
    };
    let envelope = ErrorEnvelope {
        error: MachineError {
            message: code.clone(),
            code,
            retryable,
            request_id: request_id.to_owned(),
            details: serde_json::Map::new(),
        },
    };
    (status, Json(envelope)).into_response()
}

/// Recomputes the SAS for the pending join and compares it with what the user confirmed.
///
/// The expected code is the one the broker derived when the join was recorded, from the pending
/// join's own keys and nonce plus this host's identity. Nothing in the request body can influence
/// it beyond the digits the user typed, so a peer cannot satisfy this check by supplying keys that
/// agree with each other. Both sides are normalised to digits, so `123-456` equals `123456`.
async fn sas_matches(
    state: &RemoteGatewayState,
    device_id: &str,
    confirmed: &str,
) -> Result<bool, OwnerError> {
    let pending = owner_call(state, "devices.pending_joins", serde_json::json!({})).await?;
    let entries = pending
        .as_array()
        .ok_or(OwnerError::Broker(VaultBrokerError::DeviceSync(
            DeviceSyncError::NoPendingJoin,
        )))?;
    let expected = pending_sas(entries, device_id)
        .map_err(|error| OwnerError::Broker(VaultBrokerError::DeviceSync(error)))?;
    Ok(normalize_sas(expected) == normalize_sas(confirmed))
}

/// The SAS recorded for one pending join.
///
/// Reads the shape `devices.pending_joins` actually returns — the flat settings row
/// `{deviceId, name, sasCode}` built by `settings_join_row` — not the nested relay envelope,
/// so an approval is matched against the join the user is looking at. A missing device is
/// [`DeviceSyncError::NoPendingJoin`]; a present device with no code is a malformed record.
fn pending_sas<'a>(
    entries: &'a [serde_json::Value],
    device_id: &str,
) -> Result<&'a str, DeviceSyncError> {
    let entry = entries
        .iter()
        .find(|entry| entry.get("deviceId").and_then(serde_json::Value::as_str) == Some(device_id))
        .ok_or(DeviceSyncError::NoPendingJoin)?;
    entry
        .get("sasCode")
        .and_then(serde_json::Value::as_str)
        .ok_or(DeviceSyncError::InvalidRecord)
}

#[cfg(test)]
mod tests {
    use super::{normalize_sas, pending_sas, VaultCausalQuery};
    use crate::vault::device_sync::DeviceSyncError;

    #[test]
    fn causal_query_defaults_false_for_legacy_callers() {
        assert!(!VaultCausalQuery::default().is_causal());
        assert!(!VaultCausalQuery {
            causal: Some("false".to_owned()),
        }
        .is_causal());
        assert!(!VaultCausalQuery {
            causal: Some("0".to_owned()),
        }
        .is_causal());
        assert!(VaultCausalQuery {
            causal: Some("true".to_owned()),
        }
        .is_causal());
        assert!(VaultCausalQuery {
            causal: Some("1".to_owned()),
        }
        .is_causal());
    }

    #[test]
    fn sas_comparison_ignores_the_separator_only() {
        assert_eq!(normalize_sas("123-456"), normalize_sas("123456"));
        assert_ne!(normalize_sas("123-456"), normalize_sas("123-457"));
        assert_ne!(normalize_sas(""), normalize_sas("000000"));
        assert_eq!(normalize_sas(" 123-456 "), "123456");
    }

    /// The code the approver is compared against must come from the row the settings surface
    /// renders, which is flat. Reading a nested `join` envelope instead silently failed every
    /// approval with `NoPendingJoin` while the correct code sat in the same object.
    #[test]
    fn pending_sas_reads_the_flat_settings_row() {
        let entries = vec![
            serde_json::json!({"deviceId": "dev-phone", "name": "iPhone", "sasCode": "412-908"}),
            serde_json::json!({"deviceId": "dev-tablet", "name": "iPad", "sasCode": "101-202"}),
        ];
        assert_eq!(pending_sas(&entries, "dev-phone").unwrap(), "412-908");
        assert_eq!(pending_sas(&entries, "dev-tablet").unwrap(), "101-202");
    }

    #[test]
    fn pending_sas_rejects_an_unknown_device_and_a_row_without_a_code() {
        let entries = vec![serde_json::json!({"deviceId": "dev-phone", "sasCode": "412-908"})];
        assert_eq!(
            pending_sas(&entries, "dev-absent"),
            Err(DeviceSyncError::NoPendingJoin)
        );
        let code_less = vec![serde_json::json!({"deviceId": "dev-phone"})];
        assert_eq!(
            pending_sas(&code_less, "dev-phone"),
            Err(DeviceSyncError::InvalidRecord)
        );
    }
}
