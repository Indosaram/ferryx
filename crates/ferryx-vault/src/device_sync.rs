//! Encrypted multi-device enrollment and sync (capability `vaultSyncV1`).
//!
//! The wire carries public keys and age ciphertext only. Private keys never leave a device's
//! OS keystore and plaintext never enters a sync batch. A device joins either through a
//! presence-gated six-digit SAS comparison or, between paired machines, automatically over the
//! machine channel (see `auto_sync`). Enrolled devices then share their device registry through
//! signed introductions, so every machine seals to and accepts records from every other one. A
//! device that is not approved in `Store::devices` cannot contribute items.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::Identity;
use keyferryx_core::store::{Store, StoreError, SyncRecord};

mod enrollment;
mod types;

#[cfg(any(test, feature = "test-support"))]
pub mod test_fixtures;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_auto;
#[cfg(test)]
mod tests_pack;
#[cfg(test)]
mod tests_removal;
#[cfg(test)]
mod tests_sync;

pub use enrollment::{
    apply_device_introduction_with_lock, approve_device_join_with_sink,
    auto_enroll_device_with_lock, build_device_introduction, reject_device_join_with_sink,
    remove_device_with_sink,
};
// Only the removal tests bind and read the principal index directly; production code reaches it
// through `approve_device_join_with_sink` and `remove_device_with_sink`.
pub use enrollment::{
    approve_device_join, open_authorized_store, pending_device_join, reject_device_join,
    remove_device, request_device_join,
};
#[cfg(test)]
pub use enrollment::{bind_device_principal, device_principals};
pub use types::normalize_sas;
pub use types::AuditSink;
pub use types::{
    compute_sas_code, device_principal, joiner_sas_code, DevicePubkeys, DeviceSyncError,
    EnrollmentResult, IntroducedDevice, IntroductionResult, MergeResult, PendingDeviceJoin,
    RemovalResult, SyncContext, SyncItemRecord, VaultDeviceIntroV1, VaultDeviceJoinV1, VaultSyncV1,
    MAX_DEVICES, MAX_SYNC_BATCH_BYTES, MAX_SYNC_ITEMS, VAULT_SYNC_CAPABILITY,
};

use types::{
    decode_b64, parse_device_id, parse_item_id, SYNC_ITEM_INDEX_KEY, SYNC_SIGNATURE_KEY_PREFIX,
};

/// Reserved multi-digit placeholder for `batch_index` and `total_batches` when sizing batches.
/// Since at most [`MAX_SYNC_ITEMS`] batches can exist, final stamped values are always shorter.
const BATCH_INDEX_PLACEHOLDER: usize = 999_999;

/// Resolves a stored `writer_device_id`: local `Store::add`/`update` leaves it empty (`""`),
/// so an empty stored writer defaults to the local device's own id; non-empty writers from
/// earlier sync hops are preserved verbatim.
fn effective_writer<'a>(stored_writer: &'a str, local_device_id: &'a str) -> &'a str {
    if stored_writer.is_empty() {
        local_device_id
    } else {
        stored_writer
    }
}

/// Builds a stable, size-bounded snapshot of all known item ids for one recipient, including
/// tombstones. [`Store::list`] decrypts only live rows, so the tracked sync index is the source
/// of ids that may now be deleted; rows are verified through [`Store::sync_blob`], which reads
/// tombstones and their routing metadata without decrypting a payload.
///
/// Every live id seen here is written back to the tracked index before returning. [`Store::delete`]
/// erases the blob and `list` filters tombstones, so the index is the only durable record that an
/// id once existed; without this write-back a locally authored item could never be tombstoned on
/// its peers. An id added and deleted between two snapshots therefore produces no tombstone, which
/// is correct: no peer can have received it.
///
/// Non-empty stored `writer_device_id` values are preserved across multi-hop relays; locally
/// authored items whose stored writer is empty default to `sender_device_id`.
///
/// Every record carries its writer's signature. A row received from a peer and unchanged since
/// is relayed under the signature that peer made, read back from the metadata
/// [`apply_sync_batch`] stored, because this device cannot sign for another writer. Any other
/// row -- authored here, or rewritten here since it arrived (a local update or a rekey raises
/// its version) -- holds ciphertext this device produced, so it is sealed with `identity` and
/// attributed to this device.
///
/// `home` is the vault home `store` was opened in; it names the store lock.
/// # Errors
/// Returns [`DeviceSyncError::ItemLimitReached`] above [`MAX_SYNC_ITEMS`],
/// [`DeviceSyncError::BatchTooLarge`] when one record exceeds [`MAX_SYNC_BATCH_BYTES`], and
/// [`DeviceSyncError::Store`] on persistence failures.
pub fn build_sync_batches(
    home: &Path,
    store: &mut Store<'_>,
    identity: &Identity,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let _lock = super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    build_sync_batches_with_lock(store, identity, &_lock)
}

/// Same as [`build_sync_batches`] but uses an already-held store lock.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn build_sync_batches_with_lock(
    store: &mut Store<'_>,
    identity: &Identity,
    _lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let sender_device_id = identity.device_id().to_string();
    let _ = parse_device_id(&sender_device_id)?;
    let summaries = store.list().map_err(|_| DeviceSyncError::Store)?;
    let mut ids = load_tracked_item_ids(store)?;
    let tracked_len = ids.len();
    for summary in &summaries {
        ids.insert(summary.id.to_string());
    }
    if ids.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    if ids.len() != tracked_len {
        save_existing_item_ids(store, &ids)?;
    }
    let records = ids
        .into_iter()
        .map(|id_str| {
            let id = parse_item_id(&id_str)?;
            let (version, updated_at, deleted, writer, blob) = store
                .sync_blob(&id)
                .map_err(|_| DeviceSyncError::Store)?
                .ok_or(DeviceSyncError::Store)?;
            if !deleted && blob.is_none() {
                return Err(DeviceSyncError::Store);
            }
            let blob = blob.unwrap_or_default();
            let relayed = if writer.is_empty() || writer == sender_device_id {
                None
            } else {
                load_record_signature(store, &id_str, version)?
            };
            let (writer_device_id, signature) = match relayed {
                Some(signature) => (writer, signature),
                None => {
                    let mut record = SyncRecord {
                        id: id.clone(),
                        version,
                        updated_at,
                        deleted,
                        blob: blob.clone(),
                        writer_device_id: String::new(),
                        signature: Vec::new(),
                        tombstone_blob: None,
                        tombstone_signature: None,
                    };
                    record.seal(identity);
                    (record.writer_device_id, record.signature)
                }
            };
            Ok(SyncItemRecord {
                id: id_str,
                version,
                updated_at,
                deleted,
                blob_b64: if deleted {
                    String::new()
                } else {
                    BASE64.encode(&blob)
                },
                writer_device_id,
                signature_b64: BASE64.encode(signature),
            })
        })
        .collect::<Result<Vec<_>, DeviceSyncError>>()?;
    pack_batches(identity, records)
}

/// Packs records into batches whose final serialized form is guaranteed at most
/// [`MAX_SYNC_BATCH_BYTES`].
pub fn pack_batches(
    identity: &Identity,
    records: Vec<SyncItemRecord>,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let sender_device_id = identity.device_id().to_string();
    if records.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    let mut batches = Vec::new();
    let mut current = Vec::new();
    // A real signature is 64 bytes, which base64 encodes to exactly 88 characters. Sizing the
    // estimate with an empty signature would under-count every batch by that much and let the
    // final re-serialize fail the cap instead of packing to fit.
    let signature_placeholder = "A".repeat(88);
    let encoded_size = |items: &[SyncItemRecord]| -> Result<usize, DeviceSyncError> {
        serde_json::to_vec(&VaultSyncV1 {
            sender_device_id: sender_device_id.to_owned(),
            batch_index: BATCH_INDEX_PLACEHOLDER,
            total_batches: BATCH_INDEX_PLACEHOLDER,
            items: items.to_vec(),
            signature_b64: signature_placeholder.clone(),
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
        if encoded_size(std::slice::from_ref(&item))? > MAX_SYNC_BATCH_BYTES {
            return Err(DeviceSyncError::BatchTooLarge);
        }
        if !current.is_empty() {
            batches.push(VaultSyncV1 {
                sender_device_id: sender_device_id.clone(),
                batch_index: batches.len(),
                total_batches: 0,
                items: std::mem::take(&mut current),
                signature_b64: String::new(),
            });
        }
        current.push(item);
    }
    if !current.is_empty() || batches.is_empty() {
        // An empty vault still answers with one signed, empty batch: the batch signature is how a
        // joiner learns and proves the sender's device id, so zero batches would make a vault
        // with no items impossible to join.
        batches.push(VaultSyncV1 {
            sender_device_id: sender_device_id.clone(),
            batch_index: batches.len(),
            total_batches: 0,
            items: current,
            signature_b64: String::new(),
        });
    }
    let total = batches.len();
    for (index, batch) in batches.iter_mut().enumerate() {
        batch.batch_index = index;
        batch.total_batches = total;
        // Sign last, once the counters are final: the signature covers the item records and the
        // sender id, and is computed over the exact bytes the receiver will re-serialize.
        batch.sign(identity)?;
        let final_len = serde_json::to_vec(batch)
            .map(|bytes| bytes.len())
            .map_err(|_| DeviceSyncError::InvalidRecord)?;
        if final_len > MAX_SYNC_BATCH_BYTES {
            return Err(DeviceSyncError::BatchTooLarge);
        }
    }
    Ok(batches)
}

/// Compares two records by Lamport version, then lexicographically by writer device id.
/// The relation is total for distinct writers and therefore commutative and associative:
/// two replicas converge identically regardless of merge order.
pub fn winning_record(left: &SyncItemRecord, right: &SyncItemRecord) -> bool {
    (left.version, &left.writer_device_id) >= (right.version, &right.writer_device_id)
}

fn load_tracked_item_ids(store: &Store<'_>) -> Result<BTreeSet<String>, DeviceSyncError> {
    match store
        .get_meta(SYNC_ITEM_INDEX_KEY)
        .map_err(|_| DeviceSyncError::Store)?
    {
        Some(bytes) if !bytes.is_empty() => Ok(serde_json::from_slice::<BTreeSet<String>>(&bytes)
            .map_err(|_| DeviceSyncError::Store)?),
        _ => Ok(BTreeSet::new()),
    }
}

fn record_signature_key(id: &str) -> String {
    format!("{SYNC_SIGNATURE_KEY_PREFIX}{id}")
}

/// Stored as the signed version (8 bytes, big endian) followed by the signature bytes.
fn encode_record_signature(version: i64, signature: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + signature.len());
    bytes.extend_from_slice(&version.to_be_bytes());
    bytes.extend_from_slice(signature);
    bytes
}

/// The writer signature stored for `id`, only when it was made for the row's current `version`.
fn load_record_signature(
    store: &Store<'_>,
    id: &str,
    version: i64,
) -> Result<Option<Vec<u8>>, DeviceSyncError> {
    let Some(bytes) = store
        .get_meta(&record_signature_key(id))
        .map_err(|_| DeviceSyncError::Store)?
    else {
        return Ok(None);
    };
    let Some((signed_version, signature)) = bytes.split_first_chunk::<8>() else {
        return Ok(None);
    };
    if i64::from_be_bytes(*signed_version) != version || signature.is_empty() {
        return Ok(None);
    }
    Ok(Some(signature.to_vec()))
}

fn save_existing_item_ids(
    store: &mut Store<'_>,
    ids: &BTreeSet<String>,
) -> Result<(), DeviceSyncError> {
    let bytes = serde_json::to_vec(ids).map_err(|_| DeviceSyncError::Store)?;
    store
        .set_meta(SYNC_ITEM_INDEX_KEY, &bytes)
        .map_err(|_| DeviceSyncError::Store)
}

/// Merges one batch into a recipient's store after proving the sender is approved.
///
/// The sender is authorized twice and both must hold: its device id must be an enrolled,
/// un-revoked row, and the batch must carry a valid Ed25519 signature from that row's enrolled
/// key over the records it contains. A known device id alone therefore authorizes nothing.
///
/// Unapproved and revoked senders are refused before any item is written. A batch that exceeds
/// [`MAX_SYNC_BATCH_BYTES`] or pushes the total vault item count past [`MAX_SYNC_ITEMS`] is
/// likewise refused atomically without mutating the store. Local rows with an empty stored
/// writer default to `local_device_id` during LWW tie-breaking so concurrent local writes
/// converge deterministically regardless of merge order.
///
/// # Errors
/// Returns [`DeviceSyncError::DeviceNotApproved`] for an unknown/revoked sender and
/// [`DeviceSyncError::SignatureInvalid`] when the batch was not signed by that sender,
/// [`DeviceSyncError::BatchTooLarge`] or [`DeviceSyncError::ItemLimitReached`] on limit
/// violations.
pub fn apply_sync_batch(
    home: &Path,
    store: &mut Store<'_>,
    local_device_id: &str,
    batch: &VaultSyncV1,
) -> Result<MergeResult, DeviceSyncError> {
    let _lock = super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    apply_sync_batch_with_lock(store, local_device_id, batch, &_lock)
}

/// Same as [`apply_sync_batch`] but uses an already-held store lock.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn apply_sync_batch_with_lock(
    store: &mut Store<'_>,
    local_device_id: &str,
    batch: &VaultSyncV1,
    _lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<MergeResult, DeviceSyncError> {
    let _ = parse_device_id(local_device_id)?;
    let sender_id = parse_device_id(&batch.sender_device_id)?;
    let sender = store
        .get_device(sender_id)
        .map_err(|_| DeviceSyncError::Store)?;
    let Some(sender) = sender.filter(|device| device.revoked_at.is_none()) else {
        return Err(DeviceSyncError::DeviceNotApproved);
    };
    // Verify before the size and item-limit checks: an unsigned batch is not worth parsing, and
    // this must run before any record can influence the merge.
    batch.verify(&sender.ed25519_pub)?;
    if batch.total_batches == 0
        || batch.total_batches > MAX_SYNC_ITEMS
        || batch.batch_index >= batch.total_batches
    {
        return Err(DeviceSyncError::InvalidRecord);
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
        let blob = decode_b64(&item.blob_b64)?;
        let _ = parse_device_id(&item.writer_device_id)?;
        if decode_b64(&item.signature_b64)?.is_empty() {
            return Err(DeviceSyncError::InvalidRecord);
        }
        // A live record must carry ciphertext. Accepting an empty blob would let a peer plant a
        // row at `i64::MAX` that wins LWW forever and then fails every later `Store::list`,
        // permanently breaking snapshot and removal for this vault.
        if !item.deleted && blob.is_empty() {
            return Err(DeviceSyncError::InvalidRecord);
        }
        match winners.get(&item.id) {
            Some(existing) if !winning_record(item, existing) => {}
            _ => {
                winners.insert(item.id.clone(), item.clone());
            }
        }
    }
    let mut existing_ids = load_tracked_item_ids(store)?;
    match store.list() {
        Ok(summaries) => {
            for summary in &summaries {
                existing_ids.insert(summary.id.to_string());
            }
        }
        // `Store::list` decrypts every live blob; if the store holds ciphertext sealed after this
        // device was revoked (or opaque test blobs), fall back to the tracked sync index.
        Err(StoreError::Integrity) => {}
        Err(_) => return Err(DeviceSyncError::Store),
    }
    let mut net_new: usize = 0;
    for id_str in winners.keys() {
        if !existing_ids.contains(id_str) {
            let id = parse_item_id(id_str)?;
            if store
                .sync_blob(&id)
                .map_err(|_| DeviceSyncError::Store)?
                .is_some()
            {
                existing_ids.insert(id_str.clone());
            } else {
                net_new = net_new.saturating_add(1);
            }
        }
    }
    if existing_ids.len().saturating_add(net_new) > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    let initial_tracked_len = existing_ids.len();
    let mut written = 0;
    let mut skipped = 0;
    for record in winners.values() {
        let id = parse_item_id(&record.id)?;
        let current = store.sync_blob(&id).map_err(|_| DeviceSyncError::Store)?;
        if let Some((version, _, _, writer, _)) = current {
            let stored_writer = effective_writer(&writer, local_device_id);
            if (version, stored_writer) >= (record.version, record.writer_device_id.as_str()) {
                continue;
            }
        }
        let signature = decode_b64(&record.signature_b64)?;
        match store.apply_sync_blob(
            &id,
            &SyncRecord {
                id: id.clone(),
                version: record.version,
                updated_at: record.updated_at,
                deleted: record.deleted,
                blob: decode_b64(&record.blob_b64)?,
                writer_device_id: record.writer_device_id.clone(),
                signature: signature.clone(),
                tombstone_blob: None,
                tombstone_signature: None,
            },
        ) {
            Ok(()) => {}
            // The writer is not an active device here (never introduced, or revoked) or its
            // signature does not verify: the record is not accepted, and the rest of the batch
            // still merges.
            Err(StoreError::SyncUnauthenticated) => {
                skipped += 1;
                continue;
            }
            Err(_) => return Err(DeviceSyncError::Store),
        }
        // Kept so this device can relay the record to a third device under its writer's
        // signature; the store itself remembers only the writer id.
        store
            .set_meta(
                &record_signature_key(&record.id),
                &encode_record_signature(record.version, &signature),
            )
            .map_err(|_| DeviceSyncError::Store)?;
        existing_ids.insert(record.id.clone());
        written += 1;
    }
    if written > 0 || existing_ids.len() != initial_tracked_len {
        save_existing_item_ids(store, &existing_ids)?;
    }
    Ok(MergeResult { written, skipped })
}
