//! Device enrollment, rejection, and revocation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::audit::{Audit, Event, Record, WriterGuard};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::lease::{open_anchored, revoke_principal, sync_epoch_anchor};
use keyferryx_core::store::{Device, Store, StoreError};

use super::types::{
    compute_sas_code, decode_b64, device_principal, local_vault_capabilities, method_name,
    normalize_sas, now_seconds, parse_device_id, AuditSink, DevicePubkeys, DeviceSyncError,
    DirectAuditSink, EnrollmentResult, IntroducedDevice, IntroductionResult, PendingDeviceJoin,
    RemovalResult, SyncContext, VaultDeviceIntroV1, VaultDeviceJoinV1, DEVICE_CAPABILITIES_KEY,
    DEVICE_PRINCIPALS_KEY, MAX_DEVICES, OWNER_PRINCIPAL, PENDING_JOIN_KEY, VAULT_CAUSAL_CAPABILITY,
};

/// Upper bound on capability names accepted per device inside a signed introduction.
const MAX_DEVICE_CAPABILITIES: usize = 32;
/// Upper bound on byte length of one capability name.
const MAX_CAPABILITY_LEN: usize = 64;

fn load_device_capabilities(
    store: &Store<'_>,
) -> Result<BTreeMap<String, Vec<String>>, DeviceSyncError> {
    match store
        .get_meta(DEVICE_CAPABILITIES_KEY)
        .map_err(|_| DeviceSyncError::Store)?
    {
        Some(bytes) if !bytes.is_empty() => {
            serde_json::from_slice(&bytes).map_err(|_| DeviceSyncError::InvalidRecord)
        }
        _ => Ok(BTreeMap::new()),
    }
}

fn save_device_capabilities(
    store: &mut Store<'_>,
    map: &BTreeMap<String, Vec<String>>,
) -> Result<(), DeviceSyncError> {
    let bytes = serde_json::to_vec(map).map_err(|_| DeviceSyncError::InvalidRecord)?;
    store
        .set_meta(DEVICE_CAPABILITIES_KEY, &bytes)
        .map_err(|_| DeviceSyncError::Store)
}

fn validate_capabilities(caps: &[String]) -> Result<Vec<String>, DeviceSyncError> {
    if caps.len() > MAX_DEVICE_CAPABILITIES {
        return Err(DeviceSyncError::InvalidRecord);
    }
    let mut normalized = BTreeSet::new();
    for cap in caps {
        if cap.is_empty()
            || cap.len() > MAX_CAPABILITY_LEN
            || !cap
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        {
            return Err(DeviceSyncError::InvalidRecord);
        }
        normalized.insert(cap.clone());
    }
    Ok(normalized.into_iter().collect())
}

/// Returns the sorted capability list last recorded for `device_id` from a signed introduction.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for a malformed device id or metadata, and
/// [`DeviceSyncError::Store`] on store read failures.
pub fn device_capabilities(
    store: &Store<'_>,
    device_id: &str,
) -> Result<Vec<String>, DeviceSyncError> {
    let _ = parse_device_id(device_id)?;
    Ok(load_device_capabilities(store)?
        .remove(device_id)
        .unwrap_or_default())
}

/// Whether `device_id` has advertised [`VAULT_CAUSAL_CAPABILITY`] in a verified introduction.
///
/// # Errors
/// As [`device_capabilities`].
pub fn device_supports_causal(
    store: &Store<'_>,
    device_id: &str,
) -> Result<bool, DeviceSyncError> {
    Ok(device_capabilities(store, device_id)?
        .iter()
        .any(|cap| cap == VAULT_CAUSAL_CAPABILITY))
}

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
pub fn bind_device_principal(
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
pub fn device_principals(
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

pub fn reject_device_join_with_sink(
    home: &Path,
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
) -> Result<(), DeviceSyncError> {
    let _lock = super::super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    reject_device_join_with_lock(store, sink, &_lock)
}

pub fn reject_device_join_with_lock(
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

pub fn approve_device_join_with_sink(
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

pub fn approve_device_join_with_lock(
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
    if active_count(&devices) >= MAX_DEVICES {
        return Err(DeviceSyncError::DeviceLimitReached);
    }
    let keys = JoinKeys::decode(&pending.join)?;
    // Every fallible decode above runs before the first write, so a malformed join cannot leave a
    // half-enrolled device behind. A retry that finds the device already recorded with these keys
    // is the same approval arriving twice, not a second device.
    match keys.existing(&devices) {
        Existing::SameKeys => {
            let batches = super::build_sync_batches_with_lock(store, context.identity, lock)?;
            clear_pending(store)?;
            return Ok(EnrollmentResult {
                sas_code: pending.sas_code,
                batches,
            });
        }
        Existing::Conflict => return Err(DeviceSyncError::DeviceNotApproved),
        Existing::Absent => {}
    }
    let method = context
        .presence
        .confirm(
            &format!("approve device enrollment for {}", pending.join.name),
            context.presence_timeout,
        )
        .map_err(|_| DeviceSyncError::PresenceDenied)?;
    insert_enrolled_device(
        store,
        sink,
        context.identity,
        devices,
        &pending.join,
        keys,
        method_name(method),
    )?;
    let batches = super::build_sync_batches_with_lock(store, context.identity, lock)?;
    // Cleared last: until the device row, its principal binding, the rekey and the audit entry
    // have all landed, the join stays pending so the user can retry instead of re-enrolling.
    clear_pending(store)?;
    Ok(EnrollmentResult {
        sas_code: pending.sas_code,
        batches,
    })
}

/// Audit approver recorded for a device enrolled through machine pairing.
pub const MACHINE_PAIRING_APPROVER: &str = "machine_pairing";

/// Enrolls a device whose join arrived over an authenticated machine channel, with no code and
/// no presence prompt.
///
/// The trust anchor is the machine pairing itself: the caller reached this host with a machine
/// `Control` grant the owner approved when the machines were paired, which already lets it run
/// commands here. Everything else matches the code-confirmed path: the keys are decoded before any
/// write, a retry with the same keys is a no-op, a different key under a known id is refused, and
/// the enrollment is recorded in the signed audit chain. A device the owner removed stays removed;
/// pairing again never brings it back.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for a malformed join or one naming this device,
/// [`DeviceSyncError::DeviceNotApproved`] for a removed device or a key conflict,
/// [`DeviceSyncError::DeviceLimitReached`] at the active device limit, and store/audit failures.
pub fn auto_enroll_device_with_lock(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    identity: &Identity,
    join: &VaultDeviceJoinV1,
    _lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<(), DeviceSyncError> {
    let keys = JoinKeys::decode(join)?;
    if keys.device_id == identity.device_id() {
        return Err(DeviceSyncError::InvalidRecord);
    }
    let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
    if devices
        .iter()
        .any(|entry| entry.device_id == keys.device_id && entry.revoked_at.is_some())
    {
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    match keys.existing(&devices) {
        Existing::SameKeys => return Ok(()),
        Existing::Conflict => return Err(DeviceSyncError::DeviceNotApproved),
        Existing::Absent => {}
    }
    if active_count(&devices) >= MAX_DEVICES {
        return Err(DeviceSyncError::DeviceLimitReached);
    }
    insert_enrolled_device(
        store,
        sink,
        identity,
        devices,
        join,
        keys,
        MACHINE_PAIRING_APPROVER,
    )
}

/// The public keys of a join request, decoded and checked before anything is written.
struct JoinKeys {
    device_id: DeviceId,
    recipient: age::x25519::Recipient,
    ed25519_pub: [u8; 32],
}

enum Existing {
    Absent,
    SameKeys,
    Conflict,
}

impl JoinKeys {
    fn decode(join: &VaultDeviceJoinV1) -> Result<Self, DeviceSyncError> {
        Ok(Self {
            device_id: parse_device_id(&join.device_id)?,
            recipient: join
                .x25519_recipient
                .parse()
                .map_err(|_| DeviceSyncError::InvalidRecord)?,
            ed25519_pub: <[u8; 32]>::try_from(decode_b64(&join.ed25519_pub_b64)?)
                .map_err(|_| DeviceSyncError::InvalidRecord)?,
        })
    }

    /// How an active row with this device id relates to these keys.
    fn existing(&self, devices: &[Device]) -> Existing {
        match devices
            .iter()
            .find(|entry| entry.device_id == self.device_id && entry.revoked_at.is_none())
        {
            None => Existing::Absent,
            Some(entry)
                if entry.ed25519_pub == self.ed25519_pub
                    && entry.x25519_recipient.to_string() == self.recipient.to_string() =>
            {
                Existing::SameKeys
            }
            Some(_) => Existing::Conflict,
        }
    }
}

fn active_count(devices: &[Device]) -> usize {
    devices
        .iter()
        .filter(|entry| entry.revoked_at.is_none())
        .count()
}

/// Writes the device row, binds its canonical principal, re-seals every live item to the grown
/// device set and records the enrollment in the audit chain.
fn insert_enrolled_device(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    identity: &Identity,
    devices: Vec<Device>,
    join: &VaultDeviceJoinV1,
    keys: JoinKeys,
    approver: &str,
) -> Result<(), DeviceSyncError> {
    store
        .add_device(&Device {
            device_id: keys.device_id,
            x25519_recipient: keys.recipient.clone(),
            ed25519_pub: keys.ed25519_pub,
            name: join.name.clone(),
            added_at: now_seconds(),
            revoked_at: None,
        })
        .map_err(|_| DeviceSyncError::Store)?;
    bind_device_principal(store, &join.device_id, &device_principal(&join.device_id))?;
    let mut recipients = active_recipients(devices, identity.recipient());
    recipients.push(keys.recipient);
    store
        .rekey(&recipients)
        .map_err(|_| DeviceSyncError::Store)?;
    sink.append(&owner_record(
        Event::DeviceAdded,
        join.device_id.clone(),
        Some(approver.to_owned()),
    ))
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

pub fn remove_device_with_sink(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    context: &SyncContext<'_>,
    device_id: &str,
) -> Result<RemovalResult, DeviceSyncError> {
    let _lock =
        super::super::store_lock::acquire(context.home).map_err(|_| DeviceSyncError::Store)?;
    remove_device_with_lock(store, sink, context, device_id, &_lock)
}

pub fn remove_device_with_lock(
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
    revoke_device_row(
        store,
        sink,
        context.home,
        context.identity,
        device,
        method_name(method),
    )
}

/// Revokes one active device row locally WITHOUT calling `Store::rekey`, for the resumable
/// multi-step unified machine removal flow (`RevokeLocally` -> `VaultRekey` -> `RotateSyncKey`).
///
/// Idempotent: if `device_id` is already marked revoked in `store`, returns an empty
/// [`RemovalResult`] instead of failing so a resumed removal never aborts after a crash between
/// `RevokeLocally` and `VaultRekey`.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for a malformed device id,
/// [`DeviceSyncError::DeviceNotApproved`] for self or an unknown device, and store/audit errors.
pub fn revoke_device_only_with_lock(
    store: &mut Store<'_>,
    sink: Option<&dyn AuditSink>,
    home: &Path,
    identity: &Identity,
    device_id: &str,
    approver: &str,
    _lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<RemovalResult, DeviceSyncError> {
    let id = parse_device_id(device_id)?;
    if id == identity.device_id() {
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    let device = store
        .get_device(id)
        .map_err(|_| DeviceSyncError::Store)?
        .ok_or(DeviceSyncError::DeviceNotApproved)?;
    if device.revoked_at.is_some() {
        return Ok(RemovalResult {
            rotated_items: Vec::new(),
            revoked_principals: Vec::new(),
        });
    }
    let device_id = device.device_id.to_string();
    let rotated_items = match store.list() {
        Ok(summaries) => summaries
            .into_iter()
            .map(|summary| (summary.id.to_string(), summary.title))
            .collect(),
        Err(StoreError::Integrity) => Vec::new(),
        Err(_) => return Err(DeviceSyncError::Store),
    };
    let principals = device_principals(store, &device_id)?;
    let mut leases = open_anchored(home, identity, store).map_err(|_| DeviceSyncError::Store)?;
    for principal in &principals {
        revoke_principal(&mut leases, principal).map_err(|_| DeviceSyncError::Store)?;
    }
    let epoch = leases.state_epoch();
    drop(leases);
    sync_epoch_anchor(store, epoch).map_err(|_| DeviceSyncError::Store)?;
    store
        .update_device(&Device {
            revoked_at: Some(now_seconds()),
            ..device
        })
        .map_err(|_| DeviceSyncError::Store)?;
    if let Some(sink) = sink {
        sink.append(&owner_record(
            Event::DeviceRevoked,
            device_id.clone(),
            Some(approver.to_owned()),
        ))?;
    }
    let mut bindings = load_device_principals(store)?;
    if bindings.remove(&device_id).is_some() {
        save_device_principals(store, &bindings)?;
    }
    let mut caps = load_device_capabilities(store)?;
    if caps.remove(&device_id).is_some() {
        save_device_capabilities(store, &caps)?;
    }
    Ok(RemovalResult {
        rotated_items,
        revoked_principals: principals,
    })
}

/// Revokes one active device row: its principals and their leases, the row itself, a rekey that
/// drops its recipient, the audit entry and its principal binding. Shared by owner removal and by
/// a revocation an enrolled peer introduced.
fn revoke_device_row(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    home: &Path,
    identity: &Identity,
    device: Device,
    approver: &str,
) -> Result<RemovalResult, DeviceSyncError> {
    let device_id = device.device_id.to_string();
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
    let principals = device_principals(store, &device_id)?;
    let mut leases = open_anchored(home, identity, store).map_err(|_| DeviceSyncError::Store)?;
    for principal in &principals {
        revoke_principal(&mut leases, principal).map_err(|_| DeviceSyncError::Store)?;
    }
    let epoch = leases.state_epoch();
    drop(leases);
    sync_epoch_anchor(store, epoch).map_err(|_| DeviceSyncError::Store)?;
    store
        .update_device(&Device {
            revoked_at: Some(now_seconds()),
            ..device
        })
        .map_err(|_| DeviceSyncError::Store)?;
    let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
    let recipients = active_recipients(devices, identity.recipient());
    store
        .rekey(&recipients)
        .map_err(|_| DeviceSyncError::Store)?;
    sink.append(&owner_record(
        Event::DeviceRevoked,
        device_id.clone(),
        Some(approver.to_owned()),
    ))?;
    let mut bindings = load_device_principals(store)?;
    if bindings.remove(&device_id).is_some() {
        save_device_principals(store, &bindings)?;
    }
    let mut caps = load_device_capabilities(store)?;
    if caps.remove(&device_id).is_some() {
        save_device_capabilities(store, &caps)?;
    }
    Ok(RemovalResult {
        rotated_items,
        revoked_principals: principals,
    })
}

/// This device's signed view of the device registry, for an enrolled peer using the legacy wire
/// shape (no capability fields, compatible with older builds that deny unknown fields).
///
/// Every row is listed, revoked ones included, so a removal made here reaches the peer. The local
/// device is not listed: the peer enrolled it directly.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] when the registry cannot be read.
pub fn build_device_introduction(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<VaultDeviceIntroV1, DeviceSyncError> {
    build_device_introduction_for_peer(store, identity, false)
}

/// This device's signed view of the device registry, optionally including signed capability lists
/// when `peer_supports_causal` is true.
///
/// Because older builds enforce `#[serde(deny_unknown_fields)]` on [`VaultDeviceIntroV1`] and
/// [`IntroducedDevice`], callers must pass `peer_supports_causal = true` only when the recipient
/// host advertised [`VAULT_CAUSAL_CAPABILITY`].
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] when the registry cannot be read.
pub fn build_device_introduction_for_peer(
    store: &Store<'_>,
    identity: &Identity,
    peer_supports_causal: bool,
) -> Result<VaultDeviceIntroV1, DeviceSyncError> {
    let own = identity.device_id();
    let known_caps = if peer_supports_causal {
        load_device_capabilities(store)?
    } else {
        BTreeMap::new()
    };
    let devices = store
        .list_devices()
        .map_err(|_| DeviceSyncError::Store)?
        .into_iter()
        .filter(|device| device.device_id != own)
        .map(|device| {
            let device_id = device.device_id.to_string();
            let capabilities = if peer_supports_causal && device.revoked_at.is_none() {
                known_caps.get(&device_id).cloned()
            } else {
                None
            };
            IntroducedDevice {
                device_id,
                x25519_recipient: device.x25519_recipient.to_string(),
                ed25519_pub_b64: BASE64.encode(device.ed25519_pub),
                name: device.name,
                revoked: device.revoked_at.is_some(),
                capabilities,
            }
        })
        .collect();
    let mut intro = VaultDeviceIntroV1 {
        sender_device_id: own.to_string(),
        devices,
        signature_b64: String::new(),
        capabilities: peer_supports_causal.then(local_vault_capabilities),
    };
    intro.sign(identity)?;
    Ok(intro)
}

/// Upper bound on rows one introduction may carry: every active slot plus a generous history of
/// revoked rows. Larger is refused before anything is parsed further.
const MAX_INTRODUCED_DEVICES: usize = MAX_DEVICES * 8;

/// Applies an enrolled peer's signed device registry to this one.
///
/// The sender must be an active device here and the signature must verify against its enrolled
/// key; that is the same trust a sync batch carries. Every row is decoded before the first write.
/// Then, per row:
///
/// * unknown and active: enrolled here, so later writes are sealed to it and its records are
///   accepted;
/// * unknown and revoked: recorded as revoked, so a peer that has not heard of the removal yet
///   cannot introduce it as active later;
/// * active here, revoked by the peer: revoked here, with the same lease revocation and rekey as an
///   owner removal;
/// * revoked here: stays revoked whatever the peer says, because a local removal is final;
/// * known with different keys: left alone.
///
/// Rows naming this device or the sender are ignored; both are managed by enrollment. New active
/// rows stop at the device limit. After any addition every live item is re-sealed to the grown set,
/// so items written before the introduction become readable on the new device too.
///
/// # Errors
/// Returns [`DeviceSyncError::DeviceNotApproved`] for an unknown or revoked sender,
/// [`DeviceSyncError::SignatureInvalid`] for a bad signature, [`DeviceSyncError::InvalidRecord`]
/// for a malformed or oversized introduction, and store/audit failures.
pub fn apply_device_introduction_with_lock(
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    home: &Path,
    identity: &Identity,
    intro: &VaultDeviceIntroV1,
    lock: &super::super::store_lock::VaultStoreLockGuard,
) -> Result<IntroductionResult, DeviceSyncError> {
    let sender_id = parse_device_id(&intro.sender_device_id)?;
    let sender = store
        .get_device(sender_id)
        .map_err(|_| DeviceSyncError::Store)?
        .filter(|device| device.revoked_at.is_none())
        .ok_or(DeviceSyncError::DeviceNotApproved)?;
    intro.verify(&sender.ed25519_pub)?;
    if intro.devices.len() > MAX_INTRODUCED_DEVICES {
        return Err(DeviceSyncError::InvalidRecord);
    }
    let sender_caps = intro
        .capabilities
        .as_deref()
        .map(validate_capabilities)
        .transpose()?;
    let own = identity.device_id();
    let mut rows = Vec::with_capacity(intro.devices.len());
    for entry in &intro.devices {
        let keys = JoinKeys {
            device_id: parse_device_id(&entry.device_id)?,
            recipient: entry
                .x25519_recipient
                .parse()
                .map_err(|_| DeviceSyncError::InvalidRecord)?,
            ed25519_pub: <[u8; 32]>::try_from(decode_b64(&entry.ed25519_pub_b64)?)
                .map_err(|_| DeviceSyncError::InvalidRecord)?,
        };
        let entry_caps = entry
            .capabilities
            .as_deref()
            .map(validate_capabilities)
            .transpose()?;
        if keys.device_id != own && keys.device_id != sender_id {
            rows.push((entry, keys, entry_caps));
        }
    }
    let approver = format!("introduced_by:{}", intro.sender_device_id);
    let mut result = IntroductionResult::default();
    let mut cap_updates: Vec<(String, Option<Vec<String>>)> = Vec::new();
    if let Some(caps) = sender_caps {
        cap_updates.push((intro.sender_device_id.clone(), Some(caps)));
    }
    for (entry, keys, entry_caps) in rows {
        let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
        let active = active_count(&devices);
        let local = devices
            .into_iter()
            .find(|device| device.device_id == keys.device_id);
        match (local, entry.revoked) {
            (Some(local), true) if local.revoked_at.is_none() => {
                revoke_device_row(store, sink, home, identity, local, &approver)?;
                result.revoked += 1;
            }
            (None, true) => {
                store
                    .add_device(&Device {
                        device_id: keys.device_id,
                        x25519_recipient: keys.recipient,
                        ed25519_pub: keys.ed25519_pub,
                        name: entry.name.clone(),
                        added_at: now_seconds(),
                        revoked_at: Some(now_seconds()),
                    })
                    .map_err(|_| DeviceSyncError::Store)?;
                cap_updates.push((entry.device_id.clone(), None));
            }
            (None, false) if active < MAX_DEVICES => {
                store
                    .add_device(&Device {
                        device_id: keys.device_id,
                        x25519_recipient: keys.recipient,
                        ed25519_pub: keys.ed25519_pub,
                        name: entry.name.clone(),
                        added_at: now_seconds(),
                        revoked_at: None,
                    })
                    .map_err(|_| DeviceSyncError::Store)?;
                bind_device_principal(
                    store,
                    &entry.device_id,
                    &device_principal(&entry.device_id),
                )?;
                sink.append(&owner_record(
                    Event::DeviceAdded,
                    entry.device_id.clone(),
                    Some(approver.clone()),
                ))?;
                if let Some(caps) = entry_caps {
                    cap_updates.push((entry.device_id.clone(), Some(caps)));
                }
                result.added += 1;
            }
            (Some(local), false)
                if local.revoked_at.is_none()
                    && local.ed25519_pub == keys.ed25519_pub
                    && local.x25519_recipient.to_string() == keys.recipient.to_string() =>
            {
                if let Some(caps) = entry_caps {
                    cap_updates.push((entry.device_id.clone(), Some(caps)));
                }
            }
            _ => {}
        }
    }
    if !cap_updates.is_empty() {
        let mut caps_map = load_device_capabilities(store)?;
        let mut changed = false;
        for (device_id, update) in cap_updates {
            match update {
                Some(caps) => {
                    if caps_map.get(&device_id) != Some(&caps) {
                        caps_map.insert(device_id, caps);
                        changed = true;
                    }
                }
                None => {
                    if caps_map.remove(&device_id).is_some() {
                        changed = true;
                    }
                }
            }
        }
        if changed {
            save_device_capabilities(store, &caps_map)?;
        }
    }
    if result.added > 0 {
        let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
        match store.rekey(&active_recipients(devices, identity.recipient())) {
            Ok(()) => {}
            // A row this device cannot open must not undo the registry change: later writes are
            // already sealed to the new set, and the row's writer re-seals it on its next rekey.
            Err(StoreError::Integrity) => {
                tracing::warn!("vault rekey after a device introduction skipped an unreadable row");
            }
            Err(_) => return Err(DeviceSyncError::Store),
        }
        if !super::parked_item_ids(store)?.is_empty() {
            let _ = super::retry_parked_records(store, Some(sink), lock)?;
        }
    }
    Ok(result)
}

/// Sorted, deduplicated active (unrevoked) device ids in `store`, always including `identity`.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] when the device registry cannot be read.
pub fn active_device_ids(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<Vec<String>, DeviceSyncError> {
    let mut ids = BTreeSet::new();
    ids.insert(identity.device_id().to_string());
    for device in store.list_devices().map_err(|_| DeviceSyncError::Store)? {
        if device.revoked_at.is_none() {
            ids.insert(device.device_id.to_string());
        }
    }
    Ok(ids.into_iter().collect())
}

/// Active (unrevoked) X25519 recipients in `store`, always including `identity`.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] when the device registry cannot be read.
pub fn active_recipients_for_store(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<Vec<age::x25519::Recipient>, DeviceSyncError> {
    let devices = store.list_devices().map_err(|_| DeviceSyncError::Store)?;
    Ok(active_recipients(devices, identity.recipient()))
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
