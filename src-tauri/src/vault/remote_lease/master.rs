//! Master-side handler for remote sealed leases.

use std::path::Path;
use std::sync::Arc;

use keyferryx_core::audit::{Event, Record};
use keyferryx_core::lease::{Purpose, MAX_TTL};
use keyferryx_core::policy::{PolicyDecision, PolicyPurposeKind, PolicyRequest};
use keyferryx_core::service::protocol::{Envelope, ItemSummary, Principal};
use keyferryx_core::service::{agent, Broker, BrokerError};
use keyferryx_core::store::ItemId;
use uuid::Uuid;

use super::pins::{load_pins, resolve_pin, verify_pinned_bytes};
use super::prompt::with_lease_prompt;
use super::seal::{seal_lease_payload, SealedLeasePayload};
use super::{now_unix_secs, RemoteLeaseError, VaultLeaseGrantV1, VaultLeaseRequestV1};
use crate::vault::device_sync::AuditSink;
use crate::vault::owner_ipc::{load_identity, BrokerAuditSink};

pub async fn handle_remote_lease_request(
    broker: &Arc<Broker>,
    home: &Path,
    pin_key: &[u8],
    principal: &str,
    request: &VaultLeaseRequestV1,
) -> Result<VaultLeaseGrantV1, RemoteLeaseError> {
    let result = handle_remote_lease_request_inner(broker, home, pin_key, principal, request).await;
    record_remote_lease_audit(broker, home, principal, request, &result).await;
    result
}

async fn handle_remote_lease_request_inner(
    broker: &Arc<Broker>,
    home: &Path,
    pin_key: &[u8],
    principal: &str,
    request: &VaultLeaseRequestV1,
) -> Result<VaultLeaseGrantV1, RemoteLeaseError> {
    validate_identity(principal, request)?;
    let (pins_home, pins_key) = (home.to_path_buf(), pin_key.to_vec());
    let pins = ferryx_foundation::task::spawn_blocking(move || load_pins(&pins_home, &pins_key))
        .await
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)??;
    let pin = resolve_pin(
        &pins,
        &request.pin,
        &request.item,
        &request.remote_machine_id,
    )?;
    let verified = pin.clone();
    ferryx_foundation::task::spawn_blocking(move || verify_pinned_bytes(&verified))
        .await
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)??;

    let item_uuid = Uuid::parse_str(&request.item)
        .map_err(|_| RemoteLeaseError::InvalidRequest("invalid item id".to_owned()))?;
    let item_id = ItemId::try_from(request.item.clone())
        .map_err(|_| RemoteLeaseError::InvalidRequest("invalid item id".to_owned()))?;

    let summary = load_item_metadata(broker, &item_id).await?;
    let (item_tags, title) = (summary.tags, summary.title);
    // The broker's own verified policy (signature and rollback floor checked at load), the same
    // one local leases are decided by. `policy.show` returns the stored signed envelope, so
    // parsing its `toml` field as policy text found no rule and every remote lease was asked.
    let decision = broker
        .evaluate_policy(&PolicyRequest {
            principal: principal.to_owned(),
            machine: request.remote_machine_id.clone(),
            item_id: item_uuid,
            item_tags,
            purpose_kind: PolicyPurposeKind::Exec,
            is_interpreter_exec: false,
        })
        .map_err(map_broker_error)?;
    let (ttl, max_uses) = match decision {
        PolicyDecision::Deny { .. } => return Err(RemoteLeaseError::Denied),
        PolicyDecision::Ask { .. } => return Err(RemoteLeaseError::OwnerApprovalRequired),
        PolicyDecision::Allow { ttl, max_uses } => (ttl, max_uses),
    };

    let ttl_secs = i64::try_from(ttl.as_secs())
        .unwrap_or(MAX_TTL)
        .clamp(1, MAX_TTL);
    if max_uses == 0 {
        return Err(RemoteLeaseError::InvalidRequest(
            "max_uses must be positive".to_owned(),
        ));
    }

    let prompt = lease_prompt(pin, request, principal, &title);
    let reveal_broker = Arc::clone(broker);
    let reveal_item = item_id.clone();
    let secret = ferryx_foundation::task::spawn_blocking(move || {
        with_lease_prompt(prompt, || reveal_broker.owner_reveal(&reveal_item))
    })
    .await
    .map_err(|_| RemoteLeaseError::BrokerUnavailable)?
    .map_err(map_broker_error)?;

    let now = now_unix_secs();
    let expires_at = now
        .checked_add(ttl_secs)
        .ok_or_else(|| RemoteLeaseError::InvalidRequest("TTL overflow".to_owned()))?;
    let lease_id = Uuid::new_v4();

    let payload = SealedLeasePayload {
        lease_id,
        item_id: item_uuid,
        principal: principal.to_owned(),
        remote_machine_id: request.remote_machine_id.clone(),
        secret_value: secret.as_str().to_owned(),
        item_title: title,
        purpose: Purpose::Exec {
            program_path: pin.program_path.clone(),
            program_sha256: pin.digest()?,
            argv_template: pin.argv_template(),
            env_name: pin.env_name.clone(),
            interpreter_approved: false,
        },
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

const MAX_REASON_CHARS: usize = 512;

fn sanitize_reason(reason: &str) -> String {
    let mut sanitized = String::with_capacity(reason.len().min(MAX_REASON_CHARS));
    for ch in reason.chars().take(MAX_REASON_CHARS) {
        match ch {
            '\n' | '\r' | '\t' => sanitized.push(' '),
            c if c.is_control() => {}
            c => sanitized.push(c),
        }
    }
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "(no reason given)".to_owned()
    } else {
        collapsed
    }
}

fn lease_prompt(
    pin: &super::RemoteExecPin,
    request: &VaultLeaseRequestV1,
    principal: &str,
    item_title: &str,
) -> String {
    let reason = sanitize_reason(&request.reason);
    format!(
        "Remote lease requested by {principal} from {machine}\n  \
         pin: {pin}\n  \
         item: {item_title} ({item})\n  \
         program: {program}\n  \
         sha256: {sha256}\n  \
         argv: {argv:?}\n  \
         secret goes into: {env}\n  \
         requester-supplied reason: {reason}",
        machine = request.remote_machine_id,
        pin = pin.name,
        item = request.item,
        program = pin.program_path.display(),
        sha256 = pin.program_sha256,
        argv = pin.argv,
        env = pin.env_name,
        reason = reason,
    )
}

fn validate_identity(
    principal: &str,
    request: &VaultLeaseRequestV1,
) -> Result<(), RemoteLeaseError> {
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
    if request.pin.trim().is_empty() {
        return Err(RemoteLeaseError::InvalidRequest(
            "pin is required".to_owned(),
        ));
    }
    if request.reason.chars().count() > MAX_REASON_CHARS {
        return Err(RemoteLeaseError::InvalidRequest(format!(
            "reason must be at most {MAX_REASON_CHARS} characters"
        )));
    }
    Ok(())
}

async fn load_item_metadata(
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
        .ok_or(RemoteLeaseError::Denied)
}

fn map_broker_error(error: BrokerError) -> RemoteLeaseError {
    match error {
        BrokerError::Denied => RemoteLeaseError::Denied,
        BrokerError::Rejected { .. } | BrokerError::Presence(_) => RemoteLeaseError::Rejected,
        BrokerError::BadRequest(message) => RemoteLeaseError::InvalidRequest(message),
        _ => RemoteLeaseError::BrokerUnavailable,
    }
}

/// Appends the lease outcome to the master's signed audit chain. The identity load (OS keystore)
/// and the chained append are blocking file I/O, so they run on the blocking pool.
async fn record_remote_lease_audit(
    broker: &Arc<Broker>,
    home: &Path,
    principal: &str,
    request: &VaultLeaseRequestV1,
    result: &Result<VaultLeaseGrantV1, RemoteLeaseError>,
) {
    let (event, denial_reason) = match result {
        Ok(_) => (Event::LeaseIssued, None),
        Err(error) => (Event::LeaseDenied, Some(error.code().to_owned())),
    };
    let event_name = event_name_str(&event);
    let record = Record {
        event,
        principal: principal.to_owned(),
        item_id: Uuid::parse_str(&request.item).ok().map(|id| id.to_string()),
        lease_id: result.as_ref().ok().map(|grant| grant.lease_id.to_string()),
        purpose_kind: Some("remote_exec".to_owned()),
        approver: None,
        denial_reason,
    };
    let broker = Arc::clone(broker);
    let home = home.to_path_buf();
    let appended = ferryx_foundation::task::spawn_blocking(move || {
        let identity = match load_identity(&home) {
            Ok(identity) => identity,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    event = event_name,
                    "Remote lease audit identity unavailable"
                );
                return;
            }
        };
        if let Err(error) = BrokerAuditSink::new(&broker, &identity).append(&record) {
            tracing::warn!(
                ?error,
                event = event_name,
                "Remote lease audit append failed"
            );
        }
    })
    .await;
    if let Err(error) = appended {
        tracing::warn!(%error, event = event_name, "Remote lease audit task failed");
    }
}

fn event_name_str(event: &Event) -> &'static str {
    match event {
        Event::LeaseIssued => "lease_issued",
        Event::LeaseDenied => "lease_denied",
        _ => "unknown",
    }
}
