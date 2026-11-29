//! Device enrollment, rejection, and revocation.

use keyferryx_core::audit::{Audit, Event, Record, WriterGuard};
use keyferryx_core::lease::{open_anchored, revoke_principal, sync_epoch_anchor};
use keyferryx_core::store::{Device, Store};

use super::build_sync_batches;
use super::types::{
    compute_sas_code, decode_b64, method_name, now_seconds, parse_device_id, AuditSink,
    DevicePubkeys, DeviceSyncError, DirectAuditSink, EnrollmentResult, PendingDeviceJoin,
    RemovalResult, SyncContext, VaultDeviceJoinV1, MAX_DEVICES, OWNER_PRINCIPAL, PENDING_JOIN_KEY,
};

/// Records a join request and its SAS. The caller displays `sas_code` on the existing device.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for unparsable public keys and
/// [`DeviceSyncError::Store`] for persistence failures.
pub fn request_device_join(
    store: &mut Store<'_>,
    join: VaultDeviceJoinV1,
    existing_pubkeys: &DevicePubkeys,
) -> Result<String, DeviceSyncError> {
    let _ = parse_device_id(&join.device_id)?;
    let _ = join.pubkeys().validate()?;
    let _ = existing_pubkeys.validate()?;
    let nonce = decode_b64(&join.session_nonce_b64)?;
    let sas_code = compute_sas_code(&join.pubkeys(), existing_pubkeys, &nonce)?;
    let pending = PendingDeviceJoin {
        join,
        sas_code: sas_code.clone(),
    };
    let bytes = serde_json::to_vec(&pending).map_err(|_| DeviceSyncError::InvalidRecord)?;
    store
        .set_meta(PENDING_JOIN_KEY, &bytes)
        .map_err(|_| DeviceSyncError::Store)?;
    Ok(sas_code)
}

/// Returns the currently pending join request, if any.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] or [`DeviceSyncError::InvalidRecord`] on malformed metadata.
pub fn pending_device_join(store: &Store<'_>) -> Result<Option<PendingDeviceJoin>, DeviceSyncError> {
    let Some(bytes) = store
        .get_meta(PENDING_JOIN_KEY)
        .map_err(|_| DeviceSyncError::Store)?
    else {
        return Ok(None);
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    let pending = serde_json::from_slice(&bytes).map_err(|_| DeviceSyncError::InvalidRecord)?;
    Ok(Some(pending))
}

/// Reads and clears the pending join record. Clearing happens before any state mutation, so a
/// failed approval cannot leave a stale request behind.
fn take_pending(store: &mut Store<'_>) -> Result<PendingDeviceJoin, DeviceSyncError> {
    let bytes = store
        .get_meta(PENDING_JOIN_KEY)
        .map_err(|_| DeviceSyncError::Store)?
        .ok_or(DeviceSyncError::NoPendingJoin)?;
    if bytes.is_empty() {
        return Err(DeviceSyncError::NoPendingJoin);
    }
    store
        .set_meta(PENDING_JOIN_KEY, &[])
        .map_err(|_| DeviceSyncError::Store)?;
    serde_json::from_slice(&bytes).map_err(|_| DeviceSyncError::InvalidRecord)
}

/// Rejects a pending join: no device is added and no sync batch is produced.
/// Emits `Event::Rejected` so the refusal is visible in the signed audit chain.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] or [`DeviceSyncError::Audit`] on persistence failures.
pub fn reject_device_join(
    store: &mut Store<'_>,
    audit: &Audit,
    guard: &WriterGuard,
) -> Result<(), DeviceSyncError> {
    let sink = DirectAuditSink { audit, guard };
    reject_device_join_with_sink(store, &sink)
}

fn owner_record(event: Event, device_id: String, approver: Option<String>) -> Record {
    Record {
        event,
        principal: OWNER_PRINCIPAL.to_owned(),
        item_id: None,
        lease_id: None,
        purpose_kind: Some(device_id),
        approver,
        denial_reason: None,
    }
}

pub(crate) fn reject_device_join_with_sink(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
) -> Result<(), DeviceSyncError> {
    let pending = take_pending(store)?;
    sink.append(&owner_record(Event::Rejected, pending.join.device_id, None))
}

/// Approves a pending join after SAS confirmation and broker-side OS presence.
///
/// # Errors
/// Returns [`DeviceSyncError::SasNotConfirmed`] before any mutation when `sas_confirmed` is
/// false, [`DeviceSyncError::DeviceLimitReached`] at ten devices, and presence/store/audit
/// failures on their respective boundaries.
pub fn approve_device_join(
    store: &mut Store<'_>,
    audit: &Audit,
    guard: &WriterGuard,
    context: &SyncContext<'_>,
    join_id: &str,
    sas_confirmed: bool,
) -> Result<EnrollmentResult, DeviceSyncError> {
    let sink = DirectAuditSink { audit, guard };
    approve_device_join_with_sink(store, &sink, context, join_id, sas_confirmed)
}

pub(crate) fn approve_device_join_with_sink(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    join_id: &str,
    sas_confirmed: bool,
) -> Result<EnrollmentResult, DeviceSyncError> {
    if !sas_confirmed {
        take_pending(store)?;
        sink.append(&owner_record(Event::Rejected, join_id.to_owned(), None))?;
        return Err(DeviceSyncError::SasNotConfirmed);
    }
    let pending = take_pending(store)?;
    if pending.join.device_id != join_id {
        return Err(DeviceSyncError::NoPendingJoin);
    }
    let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
    if devices.len() >= MAX_DEVICES {
        return Err(DeviceSyncError::DeviceLimitReached);
    }
    let method = context
        .presence
        .confirm("approve device enrollment", context.presence_timeout)
        .map_err(|_| DeviceSyncError::PresenceDenied)?;
    let device_id = parse_device_id(&pending.join.device_id)?;
    let recipient: age::x25519::Recipient = pending
        .join
        .x25519_recipient
        .parse()
        .map_err(|_| DeviceSyncError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(decode_b64(&pending.join.ed25519_pub_b64)?)
        .map_err(|_| DeviceSyncError::InvalidRecord)?;
    let now = now_seconds();
    store
        .add_device(&Device {
            device_id,
            x25519_recipient: recipient.clone(),
            ed25519_pub,
            name: pending.join.name.clone(),
            added_at: now,
            revoked_at: None,
        })
        .map_err(|_| DeviceSyncError::Store)?;

    let mut recipients = active_recipients(devices, context.identity.recipient());
    recipients.push(recipient);
    store
        .rekey(&recipients)
        .map_err(|_| DeviceSyncError::Store)?;
    sink.append(&owner_record(
        Event::DeviceAdded,
        pending.join.device_id,
        Some(method_name(method).to_owned()),
    ))?;
    let owner_id = context.identity.device_id().to_string();
    let batches = build_sync_batches(store, &owner_id)?;
    Ok(EnrollmentResult {
        sas_code: pending.sas_code,
        batches,
    })
}

/// Presence-gated device removal: revokes leases bound to the device, marks it revoked,
/// re-encrypts all live items without its recipient, and lists blobs it may still hold.
///
/// # Errors
/// Returns [`DeviceSyncError::PresenceDenied`] when OS presence fails, and
/// [`DeviceSyncError::DeviceNotApproved`] when the device is already revoked or unknown.
pub fn remove_device(
    store: &mut Store<'_>,
    audit: &Audit,
    guard: &WriterGuard,
    context: &SyncContext<'_>,
    device_id: &str,
) -> Result<RemovalResult, DeviceSyncError> {
    let sink = DirectAuditSink { audit, guard };
    remove_device_with_sink(store, &sink, context, device_id)
}

pub(crate) fn remove_device_with_sink(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    device_id: &str,
) -> Result<RemovalResult, DeviceSyncError> {
    let method = context
        .presence
        .confirm("remove enrolled device", context.presence_timeout)
        .map_err(|_| DeviceSyncError::PresenceDenied)?;
    let id = parse_device_id(device_id)?;
    let device = store
        .get_device(id)
        .map_err(|_| DeviceSyncError::Store)?
        .ok_or(DeviceSyncError::DeviceNotApproved)?;
    if device.revoked_at.is_some() {
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    let rotated_items = store
        .list()
        .map_err(|_| DeviceSyncError::Store)?
        .into_iter()
        .map(|summary| (summary.id.to_string(), summary.title))
        .collect();
    let mut leases =
        open_anchored(context.home, context.identity, store).map_err(|_| DeviceSyncError::Store)?;
    revoke_principal(&mut leases, &format!("device:{device_id}"))
        .map_err(|_| DeviceSyncError::Store)?;
    let epoch = leases.state_epoch();
    drop(leases);
    sync_epoch_anchor(store, epoch).map_err(|_| DeviceSyncError::Store)?;
    let now = now_seconds();
    store
        .update_device(&Device {
            revoked_at: Some(now),
            ..device
        })
        .map_err(|_| DeviceSyncError::Store)?;
    let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
    let recipients = active_recipients(devices, context.identity.recipient());
    store
        .rekey(&recipients)
        .map_err(|_| DeviceSyncError::Store)?;
    sink.append(&owner_record(
        Event::DeviceRevoked,
        device_id.to_owned(),
        Some(method_name(method).to_owned()),
    ))?;
    Ok(RemovalResult { rotated_items })
}

fn active_recipients(
    devices: Vec<Device>,
    owner_recipient: age::x25519::Recipient,
) -> Vec<age::x25519::Recipient> {
    let mut recipients = devices
        .into_iter()
        .filter(|entry| entry.revoked_at.is_none())
        .map(|entry| entry.x25519_recipient)
        .collect::<Vec<_>>();
    if !recipients
        .iter()
        .any(|existing| existing.to_string() == owner_recipient.to_string())
    {
        recipients.push(owner_recipient);
    }
    recipients
}
