//! Device enrollment, rejection, and revocation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use keyferryx_core::audit::{Audit, Event, Record, WriterGuard};
use keyferryx_core::identity::Identity;
use keyferryx_core::lease::{open_anchored, revoke_principal, sync_epoch_anchor};
use keyferryx_core::store::{Device, Store, StoreError};

use super::types::{
    compute_sas_code, decode_b64, device_principal, method_name, normalize_sas, now_seconds,
    parse_device_id, AuditSink, DevicePubkeys, DeviceSyncError, DirectAuditSink, EnrollmentResult,
    PendingDeviceJoin, RemovalResult, SyncContext, VaultDeviceJoinV1, DEVICE_PRINCIPALS_KEY,
    MAX_DEVICES, OWNER_PRINCIPAL, PENDING_JOIN_KEY,
};

/// Device id -> principals issued to it. A device may hold several (one per capability mint);
/// removal revokes all of them, so a stale capability from an earlier session cannot outlive the
/// device.
fn load_device_principals(
    store: &Store<'_>,
) -> Result<BTreeMap<String, BTreeSet<String>>, DeviceSyncError> {
    match store
        .get_meta(DEVICE_PRINCIPALS_KEY)
        .map_err(|_| DeviceSyncError::Store)?
    {
        Some(bytes) if !bytes.is_empty() => {
            serde_json::from_slice(&bytes).map_err(|_| DeviceSyncError::InvalidRecord)
        }
        _ => Ok(BTreeMap::new()),
    }
}

fn save_device_principals(
    store: &mut Store<'_>,
    map: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), DeviceSyncError> {
    let bytes = serde_json::to_vec(map).map_err(|_| DeviceSyncError::InvalidRecord)?;
    store
        .set_meta(DEVICE_PRINCIPALS_KEY, &bytes)
        .map_err(|_| DeviceSyncError::Store)
}

/// Records `principal` as issued to `device_id` so `device.remove` can revoke it later.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] or [`DeviceSyncError::InvalidRecord`] on persistence and
/// encoding failures.
pub(crate) fn bind_device_principal(
    store: &mut Store<'_>,
    device_id: &str,
    principal: &str,
) -> Result<(), DeviceSyncError> {
    let _ = parse_device_id(device_id)?;
    if principal.trim().is_empty() {
        return Err(DeviceSyncError::InvalidRecord);
    }
    let mut map = load_device_principals(store)?;
    map.entry(device_id.to_owned())
        .or_default()
        .insert(principal.to_owned());
    save_device_principals(store, &map)
}

/// Every principal to revoke when `device_id` is removed, sorted and deduplicated: the names the
/// binding index recorded for it plus the canonical [`device_principal`].
///
/// The canonical name is unconditional on purpose. A device enrolled before the binding index
/// existed has no recorded binding, and it is still the name its leases would carry, so removing
/// it must revoke that name rather than report nothing to do.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] when the binding index cannot be read.
pub(crate) fn device_principals(
    store: &Store<'_>,
    device_id: &str,
) -> Result<Vec<String>, DeviceSyncError> {
    let mut principals: BTreeSet<String> = BTreeSet::new();
    principals.insert(device_principal(device_id));
    if let Some(bound) = load_device_principals(store)?.get(device_id) {
        principals.extend(bound.iter().cloned());
    }
    Ok(principals.into_iter().collect())
}

/// Records a join request and its SAS. The caller displays `sas_code` on the existing device.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for unparsable public keys and
/// [`DeviceSyncError::Store`] for persistence failures.
pub fn request_device_join(
    home: &Path,
    store: &mut Store<'_>,
    join: VaultDeviceJoinV1,
    existing_pubkeys: &DevicePubkeys,
) -> Result<String, DeviceSyncError> {
    let _lock = super::super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    request_device_join_with_lock(store, join, existing_pubkeys, &_lock)
}

/// Same as [`request_device_join`] but uses an already-held store lock.
pub fn request_device_join_with_lock(
    store: &mut Store<'_>,
    join: VaultDeviceJoinV1,
    existing_pubkeys: &DevicePubkeys,
    _lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<String, DeviceSyncError> {
    let _ = parse_device_id(&join.device_id)?;
    let _ = join.pubkeys().validate()?;
    let _ = existing_pubkeys.validate()?;
    let nonce = decode_b64(&join.session_nonce_b64)?;
    let sas_code = compute_sas_code(&join.pubkeys(), existing_pubkeys, &nonce)?;
    // A different device asking to join while a join is pending would silently replace the code
    // the user is looking at, so their approval would apply to keys they never compared. Replacing
    // the same device's request is allowed: that is the retry path after a wrong nonce or a
    // dropped connection.
    if let Some(current) = pending_device_join(store)? {
        if current.join.device_id != join.device_id {
            return Err(DeviceSyncError::JoinPending);
        }
    }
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
pub fn pending_device_join(
    store: &Store<'_>,
) -> Result<Option<PendingDeviceJoin>, DeviceSyncError> {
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

/// Reads the pending join without clearing it, so a caller that rejects the request keeps the
/// record for a retry.
fn read_pending(store: &Store<'_>) -> Result<PendingDeviceJoin, DeviceSyncError> {
    let bytes = store
        .get_meta(PENDING_JOIN_KEY)
        .map_err(|_| DeviceSyncError::Store)?
        .ok_or(DeviceSyncError::NoPendingJoin)?;
    if bytes.is_empty() {
        return Err(DeviceSyncError::NoPendingJoin);
    }
    serde_json::from_slice(&bytes).map_err(|_| DeviceSyncError::InvalidRecord)
}

fn clear_pending(store: &mut Store<'_>) -> Result<(), DeviceSyncError> {
    store
        .set_meta(PENDING_JOIN_KEY, &[])
        .map_err(|_| DeviceSyncError::Store)
}

/// Rejects a pending join: no device is added and no sync batch is produced.
/// Emits `Event::Rejected` so the refusal is visible in the signed audit chain.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] or [`DeviceSyncError::Audit`] on persistence failures.
pub fn reject_device_join(
    home: &Path,
    store: &mut Store<'_>,
    audit: &Audit,
    guard: &WriterGuard,
) -> Result<(), DeviceSyncError> {
    let sink = DirectAuditSink { audit, guard };
    reject_device_join_with_sink(home, store, &sink)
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
    home: &Path,
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
) -> Result<(), DeviceSyncError> {
    let _lock = super::super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    reject_device_join_with_lock(store, sink, &_lock)
}

pub(crate) fn reject_device_join_with_lock(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    _lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<(), DeviceSyncError> {
    let pending = read_pending(store)?;
    clear_pending(store)?;
    sink.append(&owner_record(Event::Rejected, pending.join.device_id, None))
}

/// Approves a pending join after the user confirms the SAS, followed by broker-side OS presence.
///
/// `confirmed_sas` is the code the user actually read on both screens. It is re-derived here from
/// the pending join and this identity's public keys and compared, so a boolean alone cannot stand
/// for "the screens matched" on any route.
///
/// A refused approval never discards the pending join: only [`reject_device_join`] and a
/// successful approval consume it, so a wrong code or a dismissed prompt leaves the user able to
/// repeat the comparison instead of starting enrollment over.
///
/// # Errors
/// Returns [`DeviceSyncError::SasNotConfirmed`] when `confirmed_sas` is empty and
/// [`DeviceSyncError::SasMismatch`] when it disagrees with the derived code; both refuse before
/// any state mutation and record a `Rejected` audit entry. Also returns
/// [`DeviceSyncError::NoPendingJoin`] when `join_id` does not name the pending join,
/// [`DeviceSyncError::DeviceLimitReached`] at ten devices, and presence/store/audit failures on
/// their respective boundaries. No device is added on any error path.
pub fn approve_device_join(
    store: &mut Store<'_>,
    audit: &Audit,
    guard: &WriterGuard,
    context: &SyncContext<'_>,
    join_id: &str,
    confirmed_sas: &str,
) -> Result<EnrollmentResult, DeviceSyncError> {
    let sink = DirectAuditSink { audit, guard };
    approve_device_join_with_sink(store, &sink, context, join_id, confirmed_sas)
}

pub(crate) fn approve_device_join_with_sink(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    join_id: &str,
    confirmed_sas: &str,
) -> Result<EnrollmentResult, DeviceSyncError> {
    let _lock =
        super::super::store_lock::acquire(context.home).map_err(|_| DeviceSyncError::Store)?;
    approve_device_join_with_lock(store, sink, context, join_id, confirmed_sas, &_lock)
}

pub(crate) fn approve_device_join_with_lock(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    join_id: &str,
    confirmed_sas: &str,
    lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<EnrollmentResult, DeviceSyncError> {
    if confirmed_sas.trim().is_empty() {
        let pending = read_pending(store)?;
        sink.append(&owner_record(Event::Rejected, pending.join.device_id, None))?;
        return Err(DeviceSyncError::SasNotConfirmed);
    }
    let pending = read_pending(store)?;
    if pending.join.device_id != join_id {
        return Err(DeviceSyncError::NoPendingJoin);
    }
    let nonce = decode_b64(&pending.join.session_nonce_b64)?;
    let derived = compute_sas_code(
        &pending.join.pubkeys(),
        &DevicePubkeys::from_identity(context.identity),
        &nonce,
    )?;
    if normalize_sas(&derived) != normalize_sas(confirmed_sas) {
        sink.append(&owner_record(
            Event::Rejected,
            pending.join.device_id.clone(),
            None,
        ))?;
        return Err(DeviceSyncError::SasMismatch);
    }
    let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
    if devices
        .iter()
        .filter(|entry| entry.revoked_at.is_none())
        .count()
        >= MAX_DEVICES
    {
        return Err(DeviceSyncError::DeviceLimitReached);
    }
    let device_id = parse_device_id(&pending.join.device_id)?;
    let recipient: age::x25519::Recipient = pending
        .join
        .x25519_recipient
        .parse()
        .map_err(|_| DeviceSyncError::InvalidRecord)?;
    let ed25519_pub = <[u8; 32]>::try_from(decode_b64(&pending.join.ed25519_pub_b64)?)
        .map_err(|_| DeviceSyncError::InvalidRecord)?;
    // Every fallible decode above runs before the first write, so a malformed join cannot leave a
    // half-enrolled device behind. A retry that finds the device already recorded with these keys
    // is the same approval arriving twice, not a second device.
    if let Some(existing) = devices
        .iter()
        .find(|entry| entry.device_id == device_id && entry.revoked_at.is_none())
    {
        if existing.ed25519_pub == ed25519_pub
            && existing.x25519_recipient.to_string() == recipient.to_string()
        {
            let batches = super::build_sync_batches_with_lock(store, context.identity, lock)?;
            clear_pending(store)?;
            return Ok(EnrollmentResult {
                sas_code: pending.sas_code,
                batches,
            });
        }
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    let method = context
        .presence
        .confirm(
            &format!("approve device enrollment for {}", pending.join.name),
            context.presence_timeout,
        )
        .map_err(|_| DeviceSyncError::PresenceDenied)?;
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
    bind_device_principal(
        store,
        &pending.join.device_id,
        &device_principal(&pending.join.device_id),
    )?;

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
    let batches = super::build_sync_batches_with_lock(store, context.identity, lock)?;
    // Cleared last: until the device row, its principal binding, the rekey and the audit entry
    // have all landed, the join stays pending so the user can retry instead of re-enrolling.
    clear_pending(store)?;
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
    let _lock =
        super::super::store_lock::acquire(context.home).map_err(|_| DeviceSyncError::Store)?;
    remove_device_with_lock(store, sink, context, device_id, &_lock)
}

pub(crate) fn remove_device_with_lock(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    device_id: &str,
    _lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<RemovalResult, DeviceSyncError> {
    let id = parse_device_id(device_id)?;
    // Refused before the presence prompt: revoking the host's own row would retire the principal
    // every local lease is bound to and leave a registry entry that no re-enrollment can replace.
    if id == context.identity.device_id() {
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    let device = store
        .get_device(id)
        .map_err(|_| DeviceSyncError::Store)?
        .ok_or(DeviceSyncError::DeviceNotApproved)?;
    if device.revoked_at.is_some() {
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    let method = context
        .presence
        .confirm(
            &format!("remove enrolled device {}", device.name),
            context.presence_timeout,
        )
        .map_err(|_| DeviceSyncError::PresenceDenied)?;
    let rotated_items = match store.list() {
        Ok(summaries) => summaries
            .into_iter()
            .map(|summary| (summary.id.to_string(), summary.title))
            .collect(),
        // A row this device cannot decrypt must not block revocation. `list` decrypts every live
        // blob, so one unreadable row would otherwise make removal impossible — the same row an
        // enrolled peer can plant. Revocation and rekey still happen; only the advisory rotation
        // list comes back empty, so the caller sees "nothing to rotate" rather than an error.
        Err(StoreError::Integrity) => Vec::new(),
        Err(_) => return Err(DeviceSyncError::Store),
    };
    let principals = device_principals(store, device_id)?;
    let mut leases =
        open_anchored(context.home, context.identity, store).map_err(|_| DeviceSyncError::Store)?;
    for principal in &principals {
        revoke_principal(&mut leases, principal).map_err(|_| DeviceSyncError::Store)?;
    }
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
    let mut bindings = load_device_principals(store)?;
    if bindings.remove(device_id).is_some() {
        save_device_principals(store, &bindings)?;
    }
    Ok(RemovalResult {
        rotated_items,
        revoked_principals: principals,
    })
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

/// Opens the vault with every currently authorized recipient, so a write made after enrollment
/// is sealed to the whole enrolled device set instead of the local device alone.
///
/// [`Store::rekey`] only mutates the recipient list of the instance it runs on; the list is not
/// persisted, so a store opened with `&[identity.recipient()]` silently seals later items to one
/// device. Those items still sync, and the peer then stores a blob it cannot decrypt. Deriving
/// the set from `devices` on every open is what keeps the recipient list and the registry equal.
///
/// # Errors
/// Returns [`StoreError`] on a failed open, or when the device registry cannot be read.
pub fn open_authorized_store<'a>(
    home: &Path,
    identity: &'a Identity,
) -> Result<Store<'a>, StoreError> {
    let own = identity.recipient();
    let recipients = {
        let probe = Store::open(home, identity, std::slice::from_ref(&own))?;
        active_recipients(probe.list_devices()?, own)
    };
    Store::open(home, identity, &recipients)
}
