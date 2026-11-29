//! Master-side handler for remote sealed leases.

use std::path::Component;
use std::sync::Arc;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use keyferryx_core::lease::{is_interpreter, ArgSlot, Purpose, MAX_PARAM_BYTES, MAX_TTL};
use keyferryx_core::policy::{
    Policy, PolicyDecision, PolicyEngine, PolicyPurposeKind, PolicyRequest,
};
use keyferryx_core::service::protocol::{Envelope, ItemSummary, Principal};
use keyferryx_core::service::{agent, Broker, BrokerError};
use keyferryx_core::store::ItemId;
use rand::RngCore;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::seal::{seal_lease_payload, SealedLeasePayload};
use super::{now_unix_secs, RemoteLeaseError, VaultLeaseGrantV1, VaultLeaseRequestV1};

/// Validates and fulfills one remote lease request on the vault-owning master.
///
/// Always refuses `Purpose::Http` before policy or presence. Evaluates the broker's signed
/// policy (failing closed to ask-all on integrity issues), obtains broker-side OS presence
/// via `owner_reveal`, and seals the secret plus lease metadata to `remote_attach_pubkey_b64`.
///
/// # Errors
/// Returns typed [`RemoteLeaseError`] values with stable wire codes.
pub async fn handle_remote_lease_request(
    broker: &Arc<Broker>,
    principal: &str,
    request: &VaultLeaseRequestV1,
) -> Result<VaultLeaseGrantV1, RemoteLeaseError> {
    let is_interpreter_exec = validate_remote_request(principal, request)?;
    let item_uuid = Uuid::parse_str(&request.item)
        .map_err(|_| RemoteLeaseError::InvalidRequest("invalid item id".to_owned()))?;
    let item_id = ItemId::try_from(request.item.clone())
        .map_err(|_| RemoteLeaseError::InvalidRequest("invalid item id".to_owned()))?;

    let summary = find_item_summary(broker, &item_id).await?;
    let policy = load_broker_policy(broker).await?;
    let decision = PolicyEngine::new(&policy).evaluate(&PolicyRequest {
        principal: principal.to_owned(),
        machine: request.remote_machine_id.clone(),
        item_id: item_uuid,
        item_tags: summary.tags,
        purpose_kind: PolicyPurposeKind::Exec,
        is_interpreter_exec,
    });
    let (ttl, max_uses) = match decision {
        PolicyDecision::Deny { .. } => return Err(RemoteLeaseError::Denied),
        PolicyDecision::Allow { ttl, max_uses } | PolicyDecision::Ask { ttl, max_uses, .. } => {
            (ttl, max_uses)
        }
    };

    let ttl_secs = i64::try_from(ttl.as_secs()).unwrap_or(MAX_TTL).clamp(1, MAX_TTL);
    if max_uses == 0 {
        return Err(RemoteLeaseError::InvalidRequest(
            "max_uses must be positive".to_owned(),
        ));
    }

    // Broker-side OS presence confirmation + decrypted secret inside the single-writer broker.
    let reveal_broker = Arc::clone(broker);
    let reveal_item = item_id.clone();
    let secret = tokio::task::spawn_blocking(move || reveal_broker.owner_reveal(&reveal_item))
        .await
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?
        .map_err(map_broker_error)?;

    let now = now_unix_secs();
    let expires_at = now
        .checked_add(ttl_secs)
        .ok_or_else(|| RemoteLeaseError::InvalidRequest("TTL overflow".to_owned()))?;
    let lease_id = Uuid::new_v4();
    let mut token_bytes = Zeroizing::new([0_u8; 32]);
    rand::rngs::OsRng.fill_bytes(token_bytes.as_mut());
    let lease_token = URL_SAFE_NO_PAD.encode(token_bytes.as_ref());

    let payload = SealedLeasePayload {
        lease_id,
        item_id: item_uuid,
        principal: principal.to_owned(),
        remote_machine_id: request.remote_machine_id.clone(),
        lease_token,
        secret_value: secret.as_str().to_owned(),
        item_title: summary.title,
        purpose: request.purpose.clone(),
        expires_at,
        max_uses,
    };
    let sealed_payload_b64 = seal_lease_payload(
        &request.remote_attach_pubkey_b64,
        &request.remote_machine_id,
        &payload,
    )?;

    Ok(VaultLeaseGrantV1 {
        lease_id,
        sealed_payload_b64,
        expires_at,
    })
}

fn validate_remote_request(
    principal: &str,
    request: &VaultLeaseRequestV1,
) -> Result<bool, RemoteLeaseError> {
    if matches!(request.purpose, Purpose::Http { .. }) {
        return Err(RemoteLeaseError::HttpExecutedOnMasterOnly);
    }
    if principal.trim().is_empty() {
        return Err(RemoteLeaseError::InvalidRequest(
            "principal is required".to_owned(),
        ));
    }
    if request.remote_machine_id.trim().is_empty() {
        return Err(RemoteLeaseError::InvalidRequest(
            "remote_machine_id is required".to_owned(),
        ));
    }
    if request.remote_attach_pubkey_b64.trim().is_empty() {
        return Err(RemoteLeaseError::InvalidRequest(
            "remote_attach_pubkey_b64 is required".to_owned(),
        ));
    }
    match &request.purpose {
        Purpose::Exec {
            program_path,
            argv_template,
            env_name,
            interpreter_approved,
            ..
        } => {
            if !program_path.is_absolute()
                || program_path
                    .components()
                    .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
            {
                return Err(RemoteLeaseError::InvalidRequest(
                    "program_path must be canonical and absolute".to_owned(),
                ));
            }
            if env_name.is_empty()
                || !env_name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(RemoteLeaseError::InvalidRequest(
                    "invalid env_name".to_owned(),
                ));
            }
            for slot in argv_template {
                if let ArgSlot::Param { name, pattern } = slot {
                    if name.is_empty() || name.len() > MAX_PARAM_BYTES {
                        return Err(RemoteLeaseError::InvalidRequest(
                            "invalid parameter name".to_owned(),
                        ));
                    }
                    let anchored = format!("^(?:{pattern})$");
                    regex::Regex::new(&anchored).map_err(|_| {
                        RemoteLeaseError::InvalidRequest("invalid parameter pattern".to_owned())
                    })?;
                }
            }
            let interpreter = is_interpreter(program_path);
            if interpreter && !interpreter_approved {
                return Err(RemoteLeaseError::InterpreterNotApproved);
            }
            Ok(interpreter)
        }
        Purpose::Http { .. } => Err(RemoteLeaseError::HttpExecutedOnMasterOnly),
        _ => Err(RemoteLeaseError::UnsupportedPurpose),
    }
}

async fn find_item_summary(
    broker: &Arc<Broker>,
    item_id: &ItemId,
) -> Result<ItemSummary, RemoteLeaseError> {
    let mut anon = Principal::Anonymous;
    let envelope = Envelope {
        id: Uuid::new_v4().to_string(),
        method: "list_items".to_owned(),
        params: serde_json::json!({}),
    };
    let value = agent::dispatch(broker, &mut anon, &envelope, None)
        .await
        .map_err(map_broker_error)?;
    let summaries: Vec<ItemSummary> =
        serde_json::from_value(value).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    summaries
        .into_iter()
        .find(|summary| &summary.id == item_id)
        .ok_or_else(|| RemoteLeaseError::InvalidRequest("item not found".to_owned()))
}

async fn load_broker_policy(broker: &Arc<Broker>) -> Result<Policy, RemoteLeaseError> {
    let broker = Arc::clone(broker);
    let shown = tokio::task::spawn_blocking(move || broker.owner_policy_show())
        .await
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?
        .map_err(map_broker_error)?;
    let empty_policy =
        Policy::from_toml("").map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    if shown
        .get("integrity")
        .is_some_and(|value| !value.is_null())
    {
        return Ok(empty_policy);
    }
    let toml_text = shown
        .get("toml")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if toml_text.trim().is_empty() {
        return Ok(empty_policy);
    }
    Ok(Policy::from_toml(toml_text).unwrap_or(empty_policy))
}

fn map_broker_error(error: BrokerError) -> RemoteLeaseError {
    match error {
        BrokerError::Denied => RemoteLeaseError::Denied,
        BrokerError::Rejected { .. } | BrokerError::Presence(_) => RemoteLeaseError::Rejected,
        BrokerError::BadRequest(message) => RemoteLeaseError::InvalidRequest(message),
        _ => RemoteLeaseError::BrokerUnavailable,
    }
}
