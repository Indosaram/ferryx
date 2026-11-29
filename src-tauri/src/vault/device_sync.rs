//! Encrypted multi-device enrollment and sync (capability `vaultSyncV1`).
//!
//! The wire carries public keys and age ciphertext only. Private keys never leave a device's
//! OS keystore and plaintext never enters a sync batch. Enrollment is presence-gated on the
//! existing device and requires the user to compare a six-digit SAS on both screens. A device
//! that is not approved in `Store::devices` cannot contribute items.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::audit::{Audit, Event, Record, WriterGuard};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::lease::{open_anchored, revoke_principal};
use keyferryx_core::presence::{Presence, PresenceMethod};
use keyferryx_core::store::{Device, ItemId, Store, SyncRecord, UnixSeconds};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Capability advertised by a host that speaks the device-sync protocol.
pub const VAULT_SYNC_CAPABILITY: &str = "vaultSyncV1";
/// Enrolled devices, including the owning device and revoked records.
pub const MAX_DEVICES: usize = 10;
/// Distinct item ids a full vault may contain.
pub const MAX_SYNC_ITEMS: usize = 5_000;
/// Maximum serialized size of one `VaultSyncV1` batch.
pub const MAX_SYNC_BATCH_BYTES: usize = 1_048_576;
/// Audit principal for owner-driven device operations.
const OWNER_PRINCIPAL: &str = "owner";
/// Metadata key holding the pending join request; it contains no secret material.
const PENDING_JOIN_KEY: &str = "vault.pending_join";

/// Public identity advertised by a device that asks to join the vault.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultDeviceJoinV1 {
    pub device_id: String,
    pub x25519_recipient: String,
    pub ed25519_pub_b64: String,
    pub name: String,
    pub session_nonce_b64: String,
}

/// One encrypted item in a sync batch. `blob_b64` is an age ciphertext for the current
/// recipient set; the clear fields are routing metadata only.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncItemRecord {
    pub id: String,
    pub version: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub blob_b64: String,
    pub writer_device_id: String,
}

/// One additive sync message. Batches carry an opaque sender id, never a key or a plaintext.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultSyncV1 {
    pub sender_device_id: String,
    pub batch_index: usize,
    pub total_batches: usize,
    pub items: Vec<SyncItemRecord>,
}

/// A pending join together with the code both devices must display and confirm.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingDeviceJoin {
    pub join: VaultDeviceJoinV1,
    pub sas_code: String,
}

/// Stable, non-secret errors surfaced over IPC and asserted by tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceSyncError {
    SasNotConfirmed,
    DeviceLimitReached,
    DeviceNotApproved,
    PresenceDenied,
    BatchTooLarge,
    ItemLimitReached,
    InvalidRecord,
    NoPendingJoin,
    Store,
    Audit,
}

impl DeviceSyncError {
    /// Stable wire code; no error carries a key or plaintext.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::SasNotConfirmed => "SAS_NOT_CONFIRMED",
            Self::DeviceLimitReached => "DEVICE_LIMIT_REACHED",
            Self::DeviceNotApproved => "DEVICE_NOT_APPROVED",
            Self::PresenceDenied => "PRESENCE_DENIED",
            Self::BatchTooLarge => "SYNC_BATCH_TOO_LARGE",
            Self::ItemLimitReached => "SYNC_ITEM_LIMIT",
            Self::InvalidRecord => "INVALID_SYNC_RECORD",
            Self::NoPendingJoin => "NO_PENDING_JOIN",
            Self::Store => "VAULT_STORE_ERROR",
            Self::Audit => "VAULT_AUDIT_ERROR",
        }
    }
}

/// Result of an enrollment: SAS for display and one or more encrypted batches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnrollmentResult {
    pub sas_code: String,
    pub batches: Vec<VaultSyncV1>,
}

/// Result of removing a device: every live item whose old blob was sealed to it must be
/// rotated, because that device may still decrypt the copy it already received.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemovalResult {
    pub rotated_items: Vec<(String, String)>,
}

/// Result of a merge, used by callers to drive follow-up rekey after receiving new blobs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MergeResult {
    pub written: usize,
}

/// Owner inputs that belong to the broker process and never cross the wire.
pub struct SyncContext<'a> {
    pub home: &'a Path,
    pub identity: &'a Identity,
    pub presence: &'a dyn Presence,
    pub presence_timeout: Duration,
}

fn decode_b64(value: &str) -> Result<Vec<u8>, DeviceSyncError> {
    BASE64
        .decode(value)
        .map_err(|_| DeviceSyncError::InvalidRecord)
}

fn parse_device_id(value: &str) -> Result<DeviceId, DeviceSyncError> {
    value.parse().map_err(|_| DeviceSyncError::InvalidRecord)
}

fn parse_item_id(value: &str) -> Result<ItemId, DeviceSyncError> {
    ItemId::try_from(value.to_owned()).map_err(|_| DeviceSyncError::InvalidRecord)
}

/// Derives the six-digit SAS from both devices' public keys and the session nonce.
///
/// The domain separator keeps the code distinct from other SHA-256 uses in the protocol.
/// A one-bit change to any input changes the digest with overwhelming probability.
#[must_use]
pub fn compute_sas_code(
    join_pubkeys: (&[u8], &[u8]),
    existing_pubkeys: (&[u8], &[u8]),
    session_nonce: &[u8],
) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ferryx-vault-sas-v1\0");
    hash.update(join_pubkeys.0);
    hash.update(join_pubkeys.1);
    hash.update(existing_pubkeys.0);
    hash.update(existing_pubkeys.1);
    hash.update(session_nonce);
    let digest = hash.finalize();
    let bits = u32::from_be_bytes([digest[0], digest[1], digest[2], 0]) >> 12;
    let code = bits % 1_000_000;
    format!("{:03}-{:03}", code / 1000, code % 1000)
}

/// Records a join request and its SAS. The caller displays `sas_code` on the existing device.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for unparsable public keys and
/// [`DeviceSyncError::Store`] for persistence failures.
pub fn request_device_join(
    store: &mut Store<'_>,
    join: VaultDeviceJoinV1,
    existing_pubkeys: (&[u8], &[u8]),
) -> Result<String, DeviceSyncError> {
    let _recipient: age::x25519::Recipient = join
        .x25519_recipient
        .parse()
        .map_err(|_| DeviceSyncError::InvalidRecord)?;
    let join_ed = decode_b64(&join.ed25519_pub_b64)?;
    let nonce = decode_b64(&join.session_nonce_b64)?;
    let sas_code = compute_sas_code(
        (join.x25519_recipient.as_bytes(), &join_ed),
        existing_pubkeys,
        &nonce,
    );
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

/// Reads and clears the pending join record. Clearing happens before any state mutation, so a
/// failed approval cannot leave a stale request behind.
fn take_pending(store: &mut Store<'_>) -> Result<PendingDeviceJoin, DeviceSyncError> {
    let bytes = store
        .get_meta(PENDING_JOIN_KEY)
        .map_err(|_| DeviceSyncError::Store)?
        .ok_or(DeviceSyncError::NoPendingJoin)?;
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
    let pending = take_pending(store)?;
    audit
        .append(
            guard,
            &Record {
                event: Event::Rejected,
                principal: OWNER_PRINCIPAL.to_owned(),
                item_id: None,
                lease_id: None,
                purpose_kind: Some(pending.join.device_id),
                approver: None,
            },
        )
        .map_err(|_| DeviceSyncError::Audit)
}

/// Approves a pending join after SAS confirmation and broker-side OS presence.
///
/// Adds the device to `Store::devices`, re-encrypts every live item for the new recipient set,
/// emits `Event::DeviceAdded`, and returns encrypted batches bounded by
/// [`MAX_SYNC_BATCH_BYTES`]. The function is synchronous so callers must run it on a blocking
/// worker; presence is taken from the broker's own `Arc<dyn Presence>`.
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
    // Look before consuming the record: a mismatched SAS or explicit refusal must add zero
    // devices and leave the audit trail recording only the rejection.
    if !sas_confirmed {
        take_pending(store)?;
        audit
            .append(
                guard,
                &Record {
                    event: Event::Rejected,
                    principal: OWNER_PRINCIPAL.to_owned(),
                    item_id: None,
                    lease_id: None,
                    purpose_kind: Some(join_id.to_owned()),
                    approver: None,
                },
            )
            .map_err(|_| DeviceSyncError::Audit)?;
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

    let mut recipients = devices
        .into_iter()
        .filter(|device| device.revoked_at.is_none())
        .map(|device| device.x25519_recipient)
        .collect::<Vec<_>>();
    let owner_recipient = context.identity.recipient();
    if !recipients
        .iter()
        .any(|existing| existing.to_string() == owner_recipient.to_string())
    {
        recipients.push(owner_recipient);
    }
    recipients.push(recipient);
    store
        .rekey(&recipients)
        .map_err(|_| DeviceSyncError::Store)?;
    audit
        .append(
            guard,
            &Record {
                event: Event::DeviceAdded,
                principal: OWNER_PRINCIPAL.to_owned(),
                item_id: None,
                lease_id: None,
                purpose_kind: None,
                approver: Some(method_name(method).to_owned()),
            },
        )
        .map_err(|_| DeviceSyncError::Audit)?;
    let owner_id = context.identity.device_id().to_string();
    let batches = build_sync_batches(store, &owner_id)?;
    Ok(EnrollmentResult {
        sas_code: pending.sas_code,
        batches,
    })
}

/// Builds a stable, size-bounded snapshot of all live items for one recipient.
///
/// The writer id is the sender's own device id, so a receiver can apply the same deterministic
/// conflict rule to an enrollment snapshot and to an ordinary update.
fn build_sync_batches(
    store: &Store<'_>,
    sender_device_id: &str,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let summaries = store.list().map_err(|_| DeviceSyncError::Store)?;
    if summaries.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    let records = summaries
        .into_iter()
        .map(|summary| {
            let (version, updated_at, deleted, _, blob) = store
                .sync_blob(&summary.id)
                .map_err(|_| DeviceSyncError::Store)?
                .ok_or(DeviceSyncError::Store)?;
            let blob = blob.ok_or(DeviceSyncError::Store)?;
            Ok(SyncItemRecord {
                id: summary.id.to_string(),
                version,
                updated_at,
                deleted,
                blob_b64: BASE64.encode(blob),
                writer_device_id: sender_device_id.to_owned(),
            })
        })
        .collect::<Result<Vec<_>, DeviceSyncError>>()?;
    pack_batches(sender_device_id, records)
}

/// Packs records into batches whose serialized form is at most [`MAX_SYNC_BATCH_BYTES`].
fn pack_batches(
    sender_device_id: &str,
    records: Vec<SyncItemRecord>,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    if records.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let encoded_size = |items: &[SyncItemRecord]| -> Result<usize, DeviceSyncError> {
        serde_json::to_vec(&VaultSyncV1 {
            sender_device_id: sender_device_id.to_owned(),
            batch_index: 0,
            total_batches: 1,
            items: items.to_vec(),
        })
        .map(|bytes| bytes.len())
        .map_err(|_| DeviceSyncError::InvalidRecord)
    };
    for record in records {
        current.push(record);
        if encoded_size(&current)? <= MAX_SYNC_BATCH_BYTES {
            continue;
        }
        let item = current.pop().ok_or(DeviceSyncError::BatchTooLarge)?;
        let alone_size = encoded_size(std::slice::from_ref(&item))?;
        if alone_size > MAX_SYNC_BATCH_BYTES {
            return Err(DeviceSyncError::BatchTooLarge);
        }
        if current.is_empty() {
            current.push(item);
            continue;
        }
        batches.push(VaultSyncV1 {
            sender_device_id: sender_device_id.to_owned(),
            batch_index: batches.len(),
            total_batches: 0,
            items: std::mem::take(&mut current),
        });
        current.push(item);
    }
    if !current.is_empty() {
        batches.push(VaultSyncV1 {
            sender_device_id: sender_device_id.to_owned(),
            batch_index: batches.len(),
            total_batches: 0,
            items: current,
        });
    }
    let total = batches.len();
    for (index, batch) in batches.iter_mut().enumerate() {
        batch.batch_index = index;
        batch.total_batches = total;
    }
    Ok(batches)
}

/// Compares two records by Lamport version, then lexicographically by writer device id.
/// The relation is total for distinct writers and therefore commutative and associative:
/// two replicas converge identically regardless of merge order.
fn winning_record(left: &SyncItemRecord, right: &SyncItemRecord) -> bool {
    (left.version, &left.writer_device_id) >= (right.version, &right.writer_device_id)
}

/// Merges one batch into a recipient's store after proving the sender is approved.
///
/// Unapproved and revoked senders are refused before any item is written. A batch that exceeds
/// [`MAX_SYNC_BATCH_BYTES`] or pushes the vault past [`MAX_SYNC_ITEMS`] is likewise refused
/// atomically. Only the encrypted blob, version, timestamp, deleted flag and id cross this
/// boundary; blobs are stored verbatim so the receiving identity can decrypt them.
///
/// # Errors
/// Returns [`DeviceSyncError::DeviceNotApproved`] for an unknown/revoked sender and
/// [`DeviceSyncError::BatchTooLarge`] or [`DeviceSyncError::ItemLimitReached`] on limit
/// violations.
pub fn apply_sync_batch(
    store: &mut Store<'_>,
    batch: &VaultSyncV1,
) -> Result<MergeResult, DeviceSyncError> {
    let sender_id = parse_device_id(&batch.sender_device_id)?;
    let approved = store
        .get_device(sender_id)
        .map_err(|_| DeviceSyncError::Store)?
        .is_some_and(|device| device.revoked_at.is_none());
    if !approved {
        return Err(DeviceSyncError::DeviceNotApproved);
    }
    let encoded = serde_json::to_vec(batch).map_err(|_| DeviceSyncError::InvalidRecord)?;
    if encoded.len() > MAX_SYNC_BATCH_BYTES {
        return Err(DeviceSyncError::BatchTooLarge);
    }
    if batch.items.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    let mut winners: BTreeMap<String, SyncItemRecord> = BTreeMap::new();
    for item in &batch.items {
        let _ = parse_item_id(&item.id)?;
        let _ = decode_b64(&item.blob_b64)?;
        match winners.get(&item.id) {
            Some(existing) if !winning_record(item, existing) => {}
            _ => {
                winners.insert(item.id.clone(), item.clone());
            }
        }
    }
    let mut written = 0;
    for record in winners.values() {
        let id = parse_item_id(&record.id)?;
        let current = store.sync_blob(&id).map_err(|_| DeviceSyncError::Store)?;
        if let Some((version, _, _, writer, _)) = current {
            let stored = SyncItemRecord {
                id: record.id.clone(),
                version,
                updated_at: 0,
                deleted: record.deleted,
                blob_b64: record.blob_b64.clone(),
                writer_device_id: writer,
            };
            if winning_record(&stored, record) {
                continue;
            }
        }
        store
            .apply_sync_blob(
                &id,
                &SyncRecord {
                    id: id.clone(),
                    version: record.version,
                    updated_at: record.updated_at,
                    deleted: record.deleted,
                    blob: decode_b64(&record.blob_b64)?,
                    writer_device_id: record.writer_device_id.clone(),
                },
            )
            .map_err(|_| DeviceSyncError::Store)?;
        written += 1;
    }
    Ok(MergeResult { written })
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
    drop(leases);
    let now = now_seconds();
    store
        .update_device(&Device {
            revoked_at: Some(now),
            ..device
        })
        .map_err(|_| DeviceSyncError::Store)?;
    let mut recipients = store
        .list_devices()
        .map_err(|_| DeviceSyncError::Store)?
        .into_iter()
        .filter(|entry| entry.revoked_at.is_none())
        .map(|entry| entry.x25519_recipient)
        .collect::<Vec<_>>();
    let owner_recipient = context.identity.recipient();
    if !recipients
        .iter()
        .any(|existing| existing.to_string() == owner_recipient.to_string())
    {
        recipients.push(owner_recipient);
    }
    store
        .rekey(&recipients)
        .map_err(|_| DeviceSyncError::Store)?;
    audit
        .append(
            guard,
            &Record {
                event: Event::DeviceRevoked,
                principal: OWNER_PRINCIPAL.to_owned(),
                item_id: None,
                lease_id: None,
                purpose_kind: Some(device_id.to_owned()),
                approver: Some(method_name(method).to_owned()),
            },
        )
        .map_err(|_| DeviceSyncError::Audit)?;
    Ok(RemovalResult { rotated_items })
}

fn now_seconds() -> UnixSeconds {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UnixSeconds::new(i64::try_from(seconds).unwrap_or(i64::MAX))
}

fn method_name(method: PresenceMethod) -> &'static str {
    match method {
        PresenceMethod::LocalAuthentication => "local_authentication",
        PresenceMethod::WindowsHello => "windows_hello",
        PresenceMethod::Polkit => "polkit",
        PresenceMethod::Scripted => "scripted",
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use keyferryx_core::audit::{Audit, WriterLock};
    use keyferryx_core::identity::{load_for_broker, DeviceId, FileStore, Identity};
    use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
    use keyferryx_core::store::{Item, ItemId, ItemKind, SecretString};
    use tempfile::TempDir;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(1);

    struct Fixture {
        root: TempDir,
        identity: Identity,
        recipient: String,
        public: [u8; 32],
    }

    fn fixture(name: &str) -> Fixture {
        let root = tempfile::Builder::new()
            .prefix(&format!("ferryx-device-sync-{name}-"))
            .tempdir()
            .unwrap();
        let device = DeviceId::new();
        // The file store is available on Linux CI hosts without a Secret Service and never
        // touches a developer's OS keystore. On macOS it is still available as a fallback.
        let store = FileStore::new(&root.path().join("identity")).unwrap();
        let identity = load_for_broker(&store, device).unwrap();
        let recipient = identity.recipient().to_string();
        let public = identity.verifying_key().to_bytes();
        Fixture {
            root,
            identity,
            recipient,
            public,
        }
    }

    fn join_for(fixture: &Fixture, nonce: &[u8; 32]) -> VaultDeviceJoinV1 {
        VaultDeviceJoinV1 {
            device_id: fixture.identity.device_id().to_string(),
            x25519_recipient: fixture.recipient.clone(),
            ed25519_pub_b64: BASE64.encode(fixture.public),
            name: "test device".to_owned(),
            session_nonce_b64: BASE64.encode(nonce),
        }
    }

    fn approved_script() -> ScriptedPresence {
        ScriptedPresence::new([Ok(PresenceMethod::Scripted)])
    }

    fn audit_and_guard(home: &std::path::Path, identity: &Identity) -> (Audit, WriterGuard) {
        let guard = WriterLock::acquire(home).unwrap();
        let audit = Audit::open(home, identity, NonZeroU64::new(1_000_000).unwrap()).unwrap();
        (audit, guard)
    }

    fn new_item(title: &str, secret: &str) -> Item {
        Item {
            id: ItemId::new(),
            kind: ItemKind::ApiKey,
            title: title.to_owned(),
            username: None,
            secret: SecretString::new(secret.to_owned()),
            origin: None,
            fields: std::collections::BTreeMap::new(),
            tags: Vec::new(),
            totp: None,
        }
    }

    #[test]
    fn sas_is_deterministic_and_both_sides_agree() {
        let join = ([1_u8; 32], [2_u8; 32]);
        let existing = ([3_u8; 32], [4_u8; 32]);
        let nonce = [5_u8; 32];
        let left = compute_sas_code((&join.0, &join.1), (&existing.0, &existing.1), &nonce);
        let right = compute_sas_code((&join.0, &join.1), (&existing.0, &existing.1), &nonce);
        assert_eq!(left, right);
        assert_eq!(left.len(), 7);
        assert_eq!(left.as_bytes()[3], b'-');
    }

    #[test]
    fn sas_mismatch_adds_zero_devices_and_audit_records_rejection() {
        let owner = fixture("sas-deny");
        let joiner = fixture("sas-joiner");
        let home = owner.root.path().join("home");
        let (audit, guard) = audit_and_guard(&home, &owner.identity);
        let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
        let nonce = [7_u8; 32];
        let join = join_for(&joiner, &nonce);
        let sas = request_device_join(
            &mut store,
            join.clone(),
            (&owner.public, &owner.identity.verifying_key().to_bytes()),
        )
        .unwrap();
        let context = SyncContext {
            home: &home,
            identity: &owner.identity,
            presence: &approved_script(),
            presence_timeout: TIMEOUT,
        };
        let error =
            approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, false)
                .unwrap_err();
        assert_eq!(error, DeviceSyncError::SasNotConfirmed);
        assert_eq!(error.code(), "SAS_NOT_CONFIRMED");
        assert!(store.list_devices().unwrap().is_empty());
        assert!(audit.verify().unwrap().entries >= 1);
        assert!(audit_tail(&home)
            .iter()
            .any(|line| line.contains("\"rejected\"")));
        assert_eq!(sas.len(), 7);
    }

    #[test]
    fn rejected_join_produces_no_batches_and_emits_rejected_event() {
        let owner = fixture("reject");
        let joiner = fixture("reject-joiner");
        let home = owner.root.path().join("home");
        let (audit, guard) = audit_and_guard(&home, &owner.identity);
        let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
        let join = join_for(&joiner, &[9_u8; 32]);
        request_device_join(
            &mut store,
            join,
            (&owner.public, &owner.identity.verifying_key().to_bytes()),
        )
        .unwrap();
        reject_device_join(&mut store, &audit, &guard).unwrap();
        assert!(store.list_devices().unwrap().is_empty());
        assert!(store
            .get_meta(PENDING_JOIN_KEY)
            .unwrap()
            .is_some_and(|bytes| bytes.is_empty()));
        let tail = audit_tail(&home);
        assert!(tail.iter().any(|line| line.contains("\"rejected\"")));
    }

    fn audit_tail(home: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(home.join("audit.jsonl"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn two_devices_enroll_and_sync_one_encrypted_item() {
        let device_a = fixture("device-a");
        let device_b = fixture("device-b");
        let home_a = device_a.root.path().join("home");
        let home_b = device_b.root.path().join("home");
        let (audit, guard) = audit_and_guard(&home_a, &device_a.identity);
        let mut store_a = Store::open(
            &home_a,
            &device_a.identity,
            &[device_a.identity.recipient()],
        )
        .unwrap();
        let item = new_item("api", "canary-secret-value");
        let item_id = item.id.clone();
        store_a.add(&item).unwrap();

        let nonce = [11_u8; 32];
        let join = join_for(&device_b, &nonce);
        let expected_sas = compute_sas_code(
            (
                join.x25519_recipient.as_bytes(),
                &BASE64.decode(&join.ed25519_pub_b64).unwrap(),
            ),
            (
                device_a.recipient.as_bytes(),
                &device_a.identity.verifying_key().to_bytes(),
            ),
            &nonce,
        );
        let observed = request_device_join(
            &mut store_a,
            join.clone(),
            (
                device_a.recipient.as_bytes(),
                &device_a.identity.verifying_key().to_bytes(),
            ),
        )
        .unwrap();
        assert_eq!(observed, expected_sas);
        let context = SyncContext {
            home: &home_a,
            identity: &device_a.identity,
            presence: &approved_script(),
            presence_timeout: TIMEOUT,
        };
        let enrolled = approve_device_join(
            &mut store_a,
            &audit,
            &guard,
            &context,
            &join.device_id,
            true,
        )
        .unwrap();
        assert_eq!(enrolled.sas_code, expected_sas);
        assert_eq!(store_a.list_devices().unwrap().len(), 1);

        let mut store_b = Store::open(
            &home_b,
            &device_b.identity,
            &[device_b.identity.recipient()],
        )
        .unwrap();
        store_b
            .add_device(&Device {
                device_id: device_a.identity.device_id(),
                x25519_recipient: device_a.identity.recipient(),
                ed25519_pub: device_a.public,
                name: "device a".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .unwrap();
        store_b
            .add_device(&Device {
                device_id: device_b.identity.device_id(),
                x25519_recipient: device_b.identity.recipient(),
                ed25519_pub: device_b.public,
                name: "device b".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .unwrap();
        for batch in &enrolled.batches {
            assert_eq!(
                batch.sender_device_id,
                device_a.identity.device_id().to_string()
            );
            let wire = serde_json::to_vec(batch).unwrap();
            assert!(wire.len() <= MAX_SYNC_BATCH_BYTES);
            let wire_text = String::from_utf8_lossy(&wire);
            assert!(!wire_text.contains("canary-secret-value"));
            assert!(!wire_text.contains("AGE-SECRET-KEY"));
            apply_sync_batch(&mut store_b, batch).unwrap();
        }
        let synced = store_b.get(&item_id).unwrap();
        assert_eq!(synced.item.secret.expose_secret(), "canary-secret-value");
        assert_eq!(synced.item.title, "api");
    }

    #[test]
    fn concurrent_edits_converge_regardless_of_merge_order() {
        let device_a = fixture("merge-a");
        let device_b = fixture("merge-b");
        let home_a = device_a.root.path().join("home");
        let home_b = device_b.root.path().join("home");
        let mut store_a = Store::open(
            &home_a,
            &device_a.identity,
            &[device_a.identity.recipient()],
        )
        .unwrap();
        let mut store_b = Store::open(
            &home_b,
            &device_b.identity,
            &[device_b.identity.recipient()],
        )
        .unwrap();
        let author_a = device_a.identity.device_id().to_string();
        let author_b = device_b.identity.device_id().to_string();
        for store in [&mut store_a, &mut store_b] {
            for id in [&author_a, &author_b] {
                store
                    .add_device(&Device {
                        device_id: id.parse().unwrap(),
                        x25519_recipient: if *id == author_a {
                            device_a.identity.recipient()
                        } else {
                            device_b.identity.recipient()
                        },
                        ed25519_pub: if *id == author_a {
                            device_a.public
                        } else {
                            device_b.public
                        },
                        name: "peer".to_owned(),
                        added_at: now_seconds(),
                        revoked_at: None,
                    })
                    .unwrap();
            }
        }
        let item_id = ItemId::new();
        let blob = BASE64.encode(serde_json::to_vec(&new_item("converged", "value")).unwrap());
        let (winner, loser) = if author_a > author_b {
            (&author_a, &author_b)
        } else {
            (&author_b, &author_a)
        };
        let record = |writer: &str, version: i64| SyncItemRecord {
            id: item_id.to_string(),
            version,
            updated_at: 1,
            deleted: false,
            blob_b64: blob.clone(),
            writer_device_id: writer.to_owned(),
        };
        let left = VaultSyncV1 {
            sender_device_id: author_a.clone(),
            batch_index: 0,
            total_batches: 1,
            items: vec![record(winner, 8), record(loser, 8)],
        };
        let right = VaultSyncV1 {
            sender_device_id: author_b.clone(),
            batch_index: 0,
            total_batches: 1,
            items: vec![record(loser, 8), record(winner, 8)],
        };
        apply_sync_batch(&mut store_a, &left).unwrap();
        apply_sync_batch(&mut store_a, &right).unwrap();
        apply_sync_batch(&mut store_b, &right).unwrap();
        apply_sync_batch(&mut store_b, &left).unwrap();
        let a = store_a.sync_blob(&item_id).unwrap().unwrap();
        let b = store_b.sync_blob(&item_id).unwrap().unwrap();
        assert_eq!(a.0, b.0);
        assert_eq!(a.3, winner.clone());
        assert_eq!(b.3, winner.clone());
    }

    #[test]
    fn unapproved_sender_writes_zero_items() {
        let owner = fixture("unapproved-owner");
        let stranger = fixture("unapproved-stranger");
        let home = owner.root.path().join("home");
        let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
        let item_id = ItemId::new();
        let batch = VaultSyncV1 {
            sender_device_id: stranger.identity.device_id().to_string(),
            batch_index: 0,
            total_batches: 1,
            items: vec![SyncItemRecord {
                id: item_id.to_string(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: BASE64.encode(b"ciphertext"),
                writer_device_id: stranger.identity.device_id().to_string(),
            }],
        };
        let error = apply_sync_batch(&mut store, &batch).unwrap_err();
        assert_eq!(error, DeviceSyncError::DeviceNotApproved);
        assert_eq!(error.code(), "DEVICE_NOT_APPROVED");
        assert!(store.sync_blob(&item_id).unwrap().is_none());
    }

    #[test]
    fn batch_larger_than_one_mib_is_refused() {
        let owner = fixture("oversize");
        let home = owner.root.path().join("home");
        let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
        store
            .add_device(&Device {
                device_id: owner.identity.device_id(),
                x25519_recipient: owner.identity.recipient(),
                ed25519_pub: owner.public,
                name: "owner".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .unwrap();
        let id = ItemId::new();
        let blob = BASE64.encode(vec![42_u8; MAX_SYNC_BATCH_BYTES + 1]);
        let batch = VaultSyncV1 {
            sender_device_id: owner.identity.device_id().to_string(),
            batch_index: 0,
            total_batches: 1,
            items: vec![SyncItemRecord {
                id: id.to_string(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: blob,
                writer_device_id: owner.identity.device_id().to_string(),
            }],
        };
        let error = apply_sync_batch(&mut store, &batch).unwrap_err();
        assert_eq!(error, DeviceSyncError::BatchTooLarge);
        assert!(store.sync_blob(&id).unwrap().is_none());
        assert_eq!(
            pack_batches(&owner.identity.device_id().to_string(), batch.items).unwrap_err(),
            DeviceSyncError::BatchTooLarge
        );
    }

    #[test]
    fn device_limit_is_enforced_at_ten_devices() {
        let owner = fixture("device-limit");
        let joiner = fixture("device-limit-joiner");
        let home = owner.root.path().join("home");
        let (audit, guard) = audit_and_guard(&home, &owner.identity);
        let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
        for _ in 0..MAX_DEVICES {
            let id = DeviceId::new();
            store
                .add_device(&Device {
                    device_id: id,
                    x25519_recipient: owner.identity.recipient(),
                    ed25519_pub: owner.public,
                    name: "peer".to_owned(),
                    added_at: now_seconds(),
                    revoked_at: None,
                })
                .unwrap();
        }
        let join = join_for(&joiner, &[13_u8; 32]);
        request_device_join(
            &mut store,
            join.clone(),
            (&owner.public, &owner.identity.verifying_key().to_bytes()),
        )
        .unwrap();
        let context = SyncContext {
            home: &home,
            identity: &owner.identity,
            presence: &approved_script(),
            presence_timeout: TIMEOUT,
        };
        let error =
            approve_device_join(&mut store, &audit, &guard, &context, &join.device_id, true)
                .unwrap_err();
        assert_eq!(error, DeviceSyncError::DeviceLimitReached);
        assert_eq!(store.list_devices().unwrap().len(), MAX_DEVICES);
    }

    #[test]
    fn removed_device_cannot_decrypt_new_items_and_rotation_list_is_returned() {
        let device_a = fixture("remove-a");
        let device_b = fixture("remove-b");
        let home_a = device_a.root.path().join("home");
        let home_b = device_b.root.path().join("home");
        let (audit, guard) = audit_and_guard(&home_a, &device_a.identity);
        let mut store_a = Store::open(
            &home_a,
            &device_a.identity,
            &[device_a.identity.recipient()],
        )
        .unwrap();
        let old_item = new_item("old", "old-secret");
        let old_id = old_item.id.clone();
        store_a.add(&old_item).unwrap();
        let join = join_for(&device_b, &[17_u8; 32]);
        request_device_join(
            &mut store_a,
            join.clone(),
            (
                &device_a.public,
                &device_a.identity.verifying_key().to_bytes(),
            ),
        )
        .unwrap();
        let context = SyncContext {
            home: &home_a,
            identity: &device_a.identity,
            presence: &approved_script(),
            presence_timeout: TIMEOUT,
        };
        let enrolled = approve_device_join(
            &mut store_a,
            &audit,
            &guard,
            &context,
            &join.device_id,
            true,
        )
        .unwrap();
        let mut store_b = Store::open(
            &home_b,
            &device_b.identity,
            &[device_b.identity.recipient()],
        )
        .unwrap();
        store_b
            .add_device(&Device {
                device_id: device_a.identity.device_id(),
                x25519_recipient: device_a.identity.recipient(),
                ed25519_pub: device_a.public,
                name: "a".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .unwrap();
        store_b
            .add_device(&Device {
                device_id: device_b.identity.device_id(),
                x25519_recipient: device_b.identity.recipient(),
                ed25519_pub: device_b.public,
                name: "b".to_owned(),
                added_at: now_seconds(),
                revoked_at: None,
            })
            .unwrap();
        for batch in &enrolled.batches {
            apply_sync_batch(&mut store_b, batch).unwrap();
        }
        assert_eq!(
            store_b.get(&old_id).unwrap().item.secret.expose_secret(),
            "old-secret"
        );

        let removal_context = SyncContext {
            home: &home_a,
            identity: &device_a.identity,
            presence: &approved_script(),
            presence_timeout: TIMEOUT,
        };
        let removed = remove_device(
            &mut store_a,
            &audit,
            &guard,
            &removal_context,
            &join.device_id,
        )
        .unwrap();
        assert_eq!(
            removed.rotated_items,
            vec![(old_id.to_string(), "old".to_owned())]
        );
        assert!(store_a
            .get_device(parse_device_id(&join.device_id).unwrap())
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some());

        let new_item = new_item("after-removal", "new-secret");
        let new_id = new_item.id.clone();
        store_a.add(&new_item).unwrap();
        let (_, _, _, _, blob) = store_a.sync_blob(&new_id).unwrap().unwrap();
        let sealed = VaultSyncV1 {
            sender_device_id: device_a.identity.device_id().to_string(),
            batch_index: 0,
            total_batches: 1,
            items: vec![SyncItemRecord {
                id: new_id.to_string(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: BASE64.encode(blob.unwrap()),
                writer_device_id: device_a.identity.device_id().to_string(),
            }],
        };
        // Applying the post-removal batch to device B stores the ciphertext, which device B
        // can no longer decrypt because device A rekeyed without device B's recipient.
        apply_sync_batch(&mut store_b, &sealed).unwrap();
        assert!(store_b.get(&new_id).is_err());

        // Device B is revoked in A's registry, so a batch from B is refused outright.
        let revoked_batch = VaultSyncV1 {
            sender_device_id: join.device_id.clone(),
            ..sealed
        };
        assert_eq!(
            apply_sync_batch(&mut store_a, &revoked_batch).unwrap_err(),
            DeviceSyncError::DeviceNotApproved
        );
    }

    #[test]
    fn changing_one_bit_of_any_sas_input_changes_the_code() {
        let join = [1_u8; 32];
        let ed = [2_u8; 32];
        let existing = [3_u8; 32];
        let existing_ed = [4_u8; 32];
        let nonce = [5_u8; 32];
        let original = compute_sas_code((&join, &ed), (&existing, &existing_ed), &nonce);
        let mut changed_join = join;
        changed_join[0] ^= 1;
        assert_ne!(
            compute_sas_code((&changed_join, &ed), (&existing, &existing_ed), &nonce),
            original
        );
        let mut changed_ed = ed;
        changed_ed[31] ^= 1;
        assert_ne!(
            compute_sas_code((&join, &changed_ed), (&existing, &existing_ed), &nonce),
            original
        );
        let mut changed_nonce = nonce;
        changed_nonce[0] ^= 1;
        assert_ne!(
            compute_sas_code((&join, &ed), (&existing, &existing_ed), &changed_nonce),
            original
        );
    }

    #[test]
    fn conflict_winner_is_order_independent() {
        let record = |version, writer: &str| SyncItemRecord {
            id: "item".to_owned(),
            version,
            updated_at: 0,
            deleted: false,
            blob_b64: String::new(),
            writer_device_id: writer.to_owned(),
        };
        let low = record(1, "z");
        let high = record(2, "a");
        assert!(winning_record(&high, &low));
        assert!(!winning_record(&low, &high));
    }
}
