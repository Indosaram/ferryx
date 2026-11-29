//! Encrypted multi-device enrollment and sync (capability `vaultSyncV1`).
//!
//! The wire carries public keys and age ciphertext only. Private keys never leave a device's
//! OS keystore and plaintext never enters a sync batch. Enrollment is presence-gated on the
//! existing device and requires the user to compare a six-digit SAS on both screens. A device
//! that is not approved in `Store::devices` cannot contribute items.

use std::collections::{BTreeMap, BTreeSet};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::store::{Store, StoreError, SyncRecord};

mod enrollment;
mod types;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_ipc;
#[cfg(test)]
mod tests_pack;
#[cfg(test)]
mod tests_removal;
#[cfg(test)]
mod tests_sync;

pub(crate) use enrollment::{
    approve_device_join_with_sink, reject_device_join_with_sink, remove_device_with_sink,
};
pub use enrollment::{
    approve_device_join, pending_device_join, reject_device_join, remove_device,
    request_device_join,
};
pub(crate) use types::AuditSink;
pub use types::{
    compute_sas_code, DevicePubkeys, DeviceSyncError, EnrollmentResult, MergeResult,
    PendingDeviceJoin, RemovalResult, SyncContext, SyncItemRecord, VaultDeviceJoinV1, VaultSyncV1,
    MAX_DEVICES, MAX_SYNC_BATCH_BYTES, MAX_SYNC_ITEMS, VAULT_SYNC_CAPABILITY,
};

use types::{decode_b64, parse_device_id, parse_item_id, SYNC_ITEM_INDEX_KEY};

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

/// Builds a stable, size-bounded snapshot of all live items for one recipient.
///
/// Non-empty stored `writer_device_id` values are preserved across multi-hop relays; locally
/// authored items whose stored writer is empty default to `sender_device_id`.
///
/// # Errors
/// Returns [`DeviceSyncError::ItemLimitReached`] above [`MAX_SYNC_ITEMS`],
/// [`DeviceSyncError::BatchTooLarge`] when one record exceeds [`MAX_SYNC_BATCH_BYTES`], and
/// [`DeviceSyncError::Store`] on persistence failures.
pub fn build_sync_batches(
    store: &Store<'_>,
    sender_device_id: &str,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let _ = parse_device_id(sender_device_id)?;
    let summaries = store.list().map_err(|_| DeviceSyncError::Store)?;
    if summaries.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    let records = summaries
        .into_iter()
        .map(|summary| {
            let (version, updated_at, deleted, writer, blob) = store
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
                writer_device_id: effective_writer(&writer, sender_device_id).to_owned(),
            })
        })
        .collect::<Result<Vec<_>, DeviceSyncError>>()?;
    pack_batches(sender_device_id, records)
}

/// Packs records into batches whose final serialized form is guaranteed at most
/// [`MAX_SYNC_BATCH_BYTES`].
pub(crate) fn pack_batches(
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
            batch_index: BATCH_INDEX_PLACEHOLDER,
            total_batches: BATCH_INDEX_PLACEHOLDER,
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
        if encoded_size(std::slice::from_ref(&item))? > MAX_SYNC_BATCH_BYTES {
            return Err(DeviceSyncError::BatchTooLarge);
        }
        if !current.is_empty() {
            batches.push(VaultSyncV1 {
                sender_device_id: sender_device_id.to_owned(),
                batch_index: batches.len(),
                total_batches: 0,
                items: std::mem::take(&mut current),
            });
        }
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
pub(crate) fn winning_record(left: &SyncItemRecord, right: &SyncItemRecord) -> bool {
    (left.version, &left.writer_device_id) >= (right.version, &right.writer_device_id)
}

fn load_existing_item_ids(store: &Store<'_>) -> Result<BTreeSet<String>, DeviceSyncError> {
    let mut ids = match store
        .get_meta(SYNC_ITEM_INDEX_KEY)
        .map_err(|_| DeviceSyncError::Store)?
    {
        Some(bytes) if !bytes.is_empty() => {
            serde_json::from_slice::<BTreeSet<String>>(&bytes).map_err(|_| DeviceSyncError::Store)?
        }
        _ => BTreeSet::new(),
    };
    match store.list() {
        Ok(summaries) => {
            for summary in summaries {
                ids.insert(summary.id.to_string());
            }
        }
        // `Store::list` decrypts every live blob; if the store holds ciphertext sealed after this
        // device was revoked (or opaque test blobs), fall back to the tracked sync index.
        Err(StoreError::Integrity) => {}
        Err(_) => return Err(DeviceSyncError::Store),
    }
    Ok(ids)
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
/// Unapproved and revoked senders are refused before any item is written. A batch that exceeds
/// [`MAX_SYNC_BATCH_BYTES`] or pushes the total vault item count past [`MAX_SYNC_ITEMS`] is
/// likewise refused atomically without mutating the store. Local rows with an empty stored
/// writer default to `local_device_id` during LWW tie-breaking so concurrent local writes
/// converge deterministically regardless of merge order.
///
/// # Errors
/// Returns [`DeviceSyncError::DeviceNotApproved`] for an unknown/revoked sender and
/// [`DeviceSyncError::BatchTooLarge`] or [`DeviceSyncError::ItemLimitReached`] on limit
/// violations.
pub fn apply_sync_batch(
    store: &mut Store<'_>,
    local_device_id: &str,
    batch: &VaultSyncV1,
) -> Result<MergeResult, DeviceSyncError> {
    let _ = parse_device_id(local_device_id)?;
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
        let _ = parse_device_id(&item.writer_device_id)?;
        match winners.get(&item.id) {
            Some(existing) if !winning_record(item, existing) => {}
            _ => {
                winners.insert(item.id.clone(), item.clone());
            }
        }
    }
    let mut existing_ids = load_existing_item_ids(store)?;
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
    for record in winners.values() {
        let id = parse_item_id(&record.id)?;
        let current = store.sync_blob(&id).map_err(|_| DeviceSyncError::Store)?;
        if let Some((version, _, _, writer, _)) = current {
            let stored_writer = effective_writer(&writer, local_device_id);
            if (version, stored_writer) >= (record.version, record.writer_device_id.as_str()) {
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
        existing_ids.insert(record.id.clone());
        written += 1;
    }
    if written > 0 || existing_ids.len() != initial_tracked_len {
        save_existing_item_ids(store, &existing_ids)?;
    }
    Ok(MergeResult { written })
}
