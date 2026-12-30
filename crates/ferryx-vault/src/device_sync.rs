//! Encrypted multi-device enrollment and causal sync (`vaultSyncV1` + `vaultCausalV1`).
//!
//! The wire carries public keys and age ciphertext only. Private keys never leave a device's
//! OS keystore and plaintext never enters a sync batch. A device joins either through a
//! presence-gated six-digit SAS comparison or, between paired machines, automatically over the
//! machine channel (see `auto_sync`). Enrolled devices then share their device registry through
//! signed introductions, so every machine seals to and accepts records from every other one. A
//! device that is not approved in `Store::devices` cannot contribute items.

use std::collections::BTreeSet;
use std::path::Path;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::audit::{Event, Record};
use keyferryx_core::identity::Identity;
use keyferryx_core::store::{MergeApplyOutcome, Store, StoreError, SyncRecord};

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
    active_device_ids, active_recipients_for_store, apply_device_introduction_with_lock,
    approve_device_join_with_sink, auto_enroll_device_with_lock, build_device_introduction,
    build_device_introduction_for_peer, device_capabilities, device_supports_causal,
    reject_device_join_with_sink, remove_device_with_sink, revoke_device_only_with_lock,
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
    compute_sas_code, device_principal, joiner_sas_code, local_vault_capabilities, DevicePubkeys,
    DeviceSyncError, EnrollmentResult, IntroducedDevice, IntroductionResult, MergeResult,
    PendingDeviceJoin, RemovalResult, SyncContext, SyncItemRecord, VaultDeviceIntroV1,
    VaultDeviceJoinV1, VaultSyncV1, MAX_DEVICES, MAX_SYNC_BATCH_BYTES, MAX_SYNC_ITEMS,
    VAULT_CAUSAL_CAPABILITY, VAULT_SYNC_CAPABILITY,
};

use types::{
    decode_b64, parse_device_id, parse_item_id, SYNC_ITEM_INDEX_KEY, SYNC_SIGNATURE_KEY_PREFIX,
};
pub(crate) use types::{PARKED_ITEM_INDEX_KEY, PARKED_RECORD_KEY_PREFIX};

/// Reserved multi-digit placeholder for `batch_index` and `total_batches` when sizing batches.
/// Since at most [`MAX_SYNC_ITEMS`] batches can exist, final stamped values are always shorter.
const BATCH_INDEX_PLACEHOLDER: usize = 999_999;

/// Byte length of an Ed25519 signature.
const ED25519_SIGNATURE_LEN: usize = 64;

/// Maximum parked undecryptable records retained per item id.
const MAX_PARKED_PER_ITEM: usize = MAX_DEVICES;

/// Builds a stable, size-bounded causal snapshot of all known item ids, including sealed
/// tombstones and parked undecryptable records, for a peer that supports `vaultCausalV1`.
///
/// For a peer that does not advertise [`VAULT_CAUSAL_CAPABILITY`], use
/// [`build_sync_batches_for_peer`] with `peer_supports_causal = false` so sealed tombstones are
/// stripped to the legacy record shape while keeping the legacy signature valid.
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
    build_sync_batches_for_peer(home, store, identity, true)
}

/// Same as [`build_sync_batches`] but uses an already-held store lock.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn build_sync_batches_with_lock(
    store: &mut Store<'_>,
    identity: &Identity,
    lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    build_sync_batches_for_peer_with_lock(store, identity, true, lock)
}

/// Builds a stable, size-bounded snapshot of all known item ids tailored to whether the peer
/// supports [`VAULT_CAUSAL_CAPABILITY`].
///
/// When `peer_supports_causal` is `false`, `tombstone_blob_b64` and `tombstone_signature_b64` are
/// omitted from every record so older builds enforcing `deny_unknown_fields` deserialize the exact
/// legacy record shape and verify the legacy signature.
///
/// # Errors
/// Returns [`DeviceSyncError::ItemLimitReached`] above [`MAX_SYNC_ITEMS`],
/// [`DeviceSyncError::BatchTooLarge`] when one record exceeds [`MAX_SYNC_BATCH_BYTES`], and
/// [`DeviceSyncError::Store`] on persistence failures.
pub fn build_sync_batches_for_peer(
    home: &Path,
    store: &mut Store<'_>,
    identity: &Identity,
    peer_supports_causal: bool,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let _lock = super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    build_sync_batches_for_peer_with_lock(store, identity, peer_supports_causal, &_lock)
}

/// Same as [`build_sync_batches_for_peer`] but uses an already-held store lock.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn build_sync_batches_for_peer_with_lock(
    store: &mut Store<'_>,
    identity: &Identity,
    peer_supports_causal: bool,
    lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    let records =
        collect_sync_item_records_with_lock(store, identity, peer_supports_causal, true, lock)?;
    pack_batches(identity, records)
}

/// Collects signed [`SyncItemRecord`]s for every known item in `store`.
///
/// When `include_parked` is `false` (used by the encrypted account mailbox), any item id that
/// currently holds a parked undecryptable record is excluded so this device never overwrites an
/// unreadable server record.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn collect_sync_item_records_with_lock(
    store: &mut Store<'_>,
    identity: &Identity,
    peer_supports_causal: bool,
    include_parked: bool,
    _lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<Vec<SyncItemRecord>, DeviceSyncError> {
    let sender_device_id = identity.device_id().to_string();
    let _ = parse_device_id(&sender_device_id)?;
    let store_ids = store.all_item_ids().map_err(|_| DeviceSyncError::Store)?;
    let parked_ids = parked_item_ids(store)?;
    let mut ids = load_tracked_item_ids(store)?;
    let tracked_len = ids.len();
    let mut in_items: BTreeSet<String> = BTreeSet::new();
    for id in &store_ids {
        let id_str = id.to_string();
        in_items.insert(id_str.clone());
        ids.insert(id_str);
    }
    for id_str in &parked_ids {
        ids.insert(id_str.clone());
    }
    if ids.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }
    if ids.len() != tracked_len {
        save_existing_item_ids(store, &ids)?;
    }
    let mut records = Vec::with_capacity(ids.len());
    for id_str in ids {
        if !include_parked && parked_ids.contains(&id_str) {
            continue;
        }
        if in_items.contains(&id_str) {
            let id = parse_item_id(&id_str)?;
            let row = store
                .sync_row(&id)
                .map_err(|_| DeviceSyncError::Store)?
                .ok_or(DeviceSyncError::Store)?;
            if !row.deleted && row.blob.is_none() {
                return Err(DeviceSyncError::Store);
            }
            let blob = row.blob.unwrap_or_default();
            let relayed =
                if row.writer_device_id.is_empty() || row.writer_device_id == sender_device_id {
                    None
                } else {
                    load_record_signatures(store, &id_str, row.version)?
                };
            let (writer_device_id, signature, tombstone_blob, tombstone_signature) = match relayed {
                Some((signature, tombstone_signature)) => {
                    let (tb, tsig) = if peer_supports_causal {
                        match (row.tombstone_blob, tombstone_signature) {
                            (Some(tb), Some(tsig)) if row.deleted => (Some(tb), Some(tsig)),
                            _ => (None, None),
                        }
                    } else {
                        (None, None)
                    };
                    (row.writer_device_id, signature, tb, tsig)
                }
                None => {
                    let mut record = SyncRecord {
                        id: id.clone(),
                        version: row.version,
                        updated_at: row.updated_at,
                        deleted: row.deleted,
                        blob: blob.clone(),
                        writer_device_id: String::new(),
                        signature: Vec::new(),
                        tombstone_blob: row.tombstone_blob,
                        tombstone_signature: None,
                    };
                    record.seal(identity);
                    if !peer_supports_causal {
                        record.strip_tombstone();
                    }
                    (
                        record.writer_device_id,
                        record.signature,
                        record.tombstone_blob,
                        record.tombstone_signature,
                    )
                }
            };
            records.push(SyncItemRecord {
                id: id_str,
                version: row.version,
                updated_at: row.updated_at,
                deleted: row.deleted,
                blob_b64: if row.deleted {
                    String::new()
                } else {
                    BASE64.encode(&blob)
                },
                writer_device_id,
                signature_b64: BASE64.encode(signature),
                tombstone_blob_b64: tombstone_blob.map(|bytes| BASE64.encode(bytes)),
                tombstone_signature_b64: tombstone_signature.map(|bytes| BASE64.encode(bytes)),
            });
        } else if include_parked {
            if let Some(mut parked) = highest_parked_record(store, &id_str)? {
                // Parked records were sealed before this device was a recipient: relay verbatim under
                // the original writer's signature rather than dropping or tombstoning the item id.
                if !peer_supports_causal {
                    parked.strip_tombstone();
                }
                records.push(parked);
            }
        }
    }
    Ok(records)
}

/// Rekeys every decryptable item (and sealed tombstone) in `store` to all active enrolled devices
/// plus `identity`, clearing stale relayed signatures so subsequent exports sign under `identity`.
/// Returns the sorted active device ids sealed to.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn rekey_store_to_active_devices_with_lock(
    store: &mut Store<'_>,
    identity: &Identity,
    lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<Vec<String>, DeviceSyncError> {
    let active_ids = active_device_ids(store, identity)?;
    let recipients = active_recipients_for_store(store, identity)?;
    match store.rekey(&recipients) {
        Ok(()) => {}
        Err(StoreError::Integrity) => {
            tracing::warn!("vault rekey to active devices skipped an unreadable row");
        }
        Err(_) => return Err(DeviceSyncError::Store),
    }
    clear_all_record_signatures(store, lock)?;
    Ok(active_ids)
}

fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    let last = bytes.last_mut()?;
    if *last >= 0x7f {
        return None;
    }
    *last += 1;
    String::from_utf8(bytes).ok()
}

/// Clears every cached relayed record signature in one atomic SQLite DELETE instead of one
/// autocommit `set_meta` fsync per item. [`load_record_signatures`] treats missing and empty rows
/// identically.
fn clear_all_record_signatures(
    store: &mut Store<'_>,
    lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<(), DeviceSyncError> {
    let db_path = lock.path().parent().map(|home| home.join("vault.db"));
    if let (Some(db_path), Some(upper_bound)) = (
        db_path.filter(|path| path.exists()),
        prefix_upper_bound(SYNC_SIGNATURE_KEY_PREFIX),
    ) {
        let conn = rusqlite::Connection::open(&db_path).map_err(|_| DeviceSyncError::Store)?;
        conn.busy_timeout(std::time::Duration::from_millis(5_000))
            .map_err(|_| DeviceSyncError::Store)?;
        conn.execute(
            "DELETE FROM meta WHERE key >= ?1 AND key < ?2",
            rusqlite::params![SYNC_SIGNATURE_KEY_PREFIX, upper_bound],
        )
        .map_err(|_| DeviceSyncError::Store)?;
        return Ok(());
    }
    for id in store.all_item_ids().map_err(|_| DeviceSyncError::Store)? {
        store
            .set_meta(&record_signature_key(&id.to_string()), &[])
            .map_err(|_| DeviceSyncError::Store)?;
    }
    Ok(())
}

/// Packs records into batches whose final serialized form is guaranteed at most
/// [`MAX_SYNC_BATCH_BYTES`].
pub fn pack_batches(
    identity: &Identity,
    records: Vec<SyncItemRecord>,
) -> Result<Vec<VaultSyncV1>, DeviceSyncError> {
    struct ByteCounter(usize);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn json_len<T: serde::Serialize>(value: &T) -> Result<usize, DeviceSyncError> {
        let mut counter = ByteCounter(0);
        serde_json::to_writer(&mut counter, value).map_err(|_| DeviceSyncError::InvalidRecord)?;
        Ok(counter.0)
    }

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
    // Compact JSON serializes `items` as `[item_0,item_1,...]`, so the exact envelope byte length
    // is `empty_envelope_len + sum(item_len) + max(0, k - 1)`.
    let envelope_overhead = json_len(&VaultSyncV1 {
        sender_device_id: sender_device_id.to_owned(),
        batch_index: BATCH_INDEX_PLACEHOLDER,
        total_batches: BATCH_INDEX_PLACEHOLDER,
        items: Vec::new(),
        signature_b64: signature_placeholder,
    })?;
    let mut current_bytes = envelope_overhead;
    for record in records {
        let rec_bytes = json_len(&record)?;
        if envelope_overhead.saturating_add(rec_bytes) > MAX_SYNC_BATCH_BYTES {
            return Err(DeviceSyncError::BatchTooLarge);
        }
        let comma_bytes = usize::from(!current.is_empty());
        if !current.is_empty()
            && current_bytes
                .saturating_add(comma_bytes)
                .saturating_add(rec_bytes)
                > MAX_SYNC_BATCH_BYTES
        {
            batches.push(VaultSyncV1 {
                sender_device_id: sender_device_id.clone(),
                batch_index: batches.len(),
                total_batches: 0,
                items: std::mem::take(&mut current),
                signature_b64: String::new(),
            });
            current_bytes = envelope_overhead;
        }
        let sep = usize::from(!current.is_empty());
        current.push(record);
        current_bytes = current_bytes.saturating_add(sep).saturating_add(rec_bytes);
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

/// Stored as the signed version (8 bytes, big endian) followed by the 64-byte record signature,
/// and optionally the 64-byte tombstone signature when the row carries a sealed tombstone.
/// Backward-compatible with existing 72-byte entries (`version || signature`).
fn encode_record_signatures(
    version: i64,
    signature: &[u8],
    tombstone_signature: Option<&[u8]>,
) -> Vec<u8> {
    let extra = tombstone_signature.map_or(0, <[u8]>::len);
    let mut bytes = Vec::with_capacity(8 + signature.len() + extra);
    bytes.extend_from_slice(&version.to_be_bytes());
    bytes.extend_from_slice(signature);
    if let Some(tsig) = tombstone_signature {
        bytes.extend_from_slice(tsig);
    }
    bytes
}

/// A record signature and, for a deleted item, its tombstone signature.
type RecordSignatures = (Vec<u8>, Option<Vec<u8>>);

/// Returns `Some(has_tombstone_signature)` when `bytes` holds valid cached writer signature(s)
/// for `version`, matching [`load_record_signatures`] byte-for-byte.
pub(crate) fn cached_signature_has_tombstone(bytes: &[u8], version: i64) -> Option<bool> {
    let (signed_version, rest) = bytes.split_first_chunk::<8>()?;
    if i64::from_be_bytes(*signed_version) != version || rest.is_empty() {
        return None;
    }
    if rest.len() == ED25519_SIGNATURE_LEN {
        Some(false)
    } else if rest.len() == ED25519_SIGNATURE_LEN * 2 {
        Some(true)
    } else {
        None
    }
}

/// The writer signatures stored for `id`, only when they were made for the row's current `version`.
fn load_record_signatures(
    store: &Store<'_>,
    id: &str,
    version: i64,
) -> Result<Option<RecordSignatures>, DeviceSyncError> {
    let Some(bytes) = store
        .get_meta(&record_signature_key(id))
        .map_err(|_| DeviceSyncError::Store)?
    else {
        return Ok(None);
    };
    let Some(has_tombstone_sig) = cached_signature_has_tombstone(&bytes, version) else {
        return Ok(None);
    };
    let rest = &bytes[8..];
    if !has_tombstone_sig {
        Ok(Some((rest.to_vec(), None)))
    } else {
        Ok(Some((
            rest[..ED25519_SIGNATURE_LEN].to_vec(),
            Some(rest[ED25519_SIGNATURE_LEN..].to_vec()),
        )))
    }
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

fn parked_record_key(id: &str) -> String {
    format!("{PARKED_RECORD_KEY_PREFIX}{id}")
}

fn load_parked_item_ids(store: &Store<'_>) -> Result<BTreeSet<String>, DeviceSyncError> {
    match store
        .get_meta(PARKED_ITEM_INDEX_KEY)
        .map_err(|_| DeviceSyncError::Store)?
    {
        Some(bytes) if !bytes.is_empty() => {
            serde_json::from_slice::<BTreeSet<String>>(&bytes).map_err(|_| DeviceSyncError::Store)
        }
        _ => Ok(BTreeSet::new()),
    }
}

fn save_parked_item_ids(
    store: &mut Store<'_>,
    ids: &BTreeSet<String>,
) -> Result<(), DeviceSyncError> {
    let bytes = serde_json::to_vec(ids).map_err(|_| DeviceSyncError::Store)?;
    store
        .set_meta(PARKED_ITEM_INDEX_KEY, &bytes)
        .map_err(|_| DeviceSyncError::Store)
}

/// Lists every item id currently holding one or more parked undecryptable sync records.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] when metadata cannot be read.
pub fn parked_item_ids(store: &Store<'_>) -> Result<BTreeSet<String>, DeviceSyncError> {
    load_parked_item_ids(store)
}

/// Returns the parked undecryptable sync records stored for `item_id`, newest version first.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] for a malformed item id and
/// [`DeviceSyncError::Store`] on store read failures.
pub fn parked_records(
    store: &Store<'_>,
    item_id: &str,
) -> Result<Vec<SyncItemRecord>, DeviceSyncError> {
    let _ = parse_item_id(item_id)?;
    match store
        .get_meta(&parked_record_key(item_id))
        .map_err(|_| DeviceSyncError::Store)?
    {
        Some(bytes) if !bytes.is_empty() => serde_json::from_slice::<Vec<SyncItemRecord>>(&bytes)
            .map_err(|_| DeviceSyncError::Store),
        _ => Ok(Vec::new()),
    }
}

fn highest_parked_record(
    store: &Store<'_>,
    item_id: &str,
) -> Result<Option<SyncItemRecord>, DeviceSyncError> {
    Ok(parked_records(store, item_id)?.into_iter().next())
}

fn save_parked_records_for_item(
    store: &mut Store<'_>,
    item_id: &str,
    records: &[SyncItemRecord],
) -> Result<(), DeviceSyncError> {
    let mut index = load_parked_item_ids(store)?;
    if records.is_empty() {
        store
            .set_meta(&parked_record_key(item_id), &[])
            .map_err(|_| DeviceSyncError::Store)?;
        if index.remove(item_id) {
            save_parked_item_ids(store, &index)?;
        }
    } else {
        let bytes = serde_json::to_vec(records).map_err(|_| DeviceSyncError::Store)?;
        store
            .set_meta(&parked_record_key(item_id), &bytes)
            .map_err(|_| DeviceSyncError::Store)?;
        if index.insert(item_id.to_owned()) {
            save_parked_item_ids(store, &index)?;
        }
    }
    Ok(())
}

fn park_undecryptable_record(
    store: &mut Store<'_>,
    wire: &SyncItemRecord,
) -> Result<(), DeviceSyncError> {
    let mut records = parked_records(store, &wire.id)?;
    if let Some(existing) = records
        .iter_mut()
        .find(|entry| entry.writer_device_id == wire.writer_device_id)
    {
        let incoming_rank = (
            wire.version,
            wire.updated_at,
            wire.tombstone_blob_b64.is_some(),
        );
        let existing_rank = (
            existing.version,
            existing.updated_at,
            existing.tombstone_blob_b64.is_some(),
        );
        if incoming_rank > existing_rank {
            *existing = wire.clone();
        } else {
            return Ok(());
        }
    } else {
        records.push(wire.clone());
    }
    records.sort_by(|left, right| {
        (
            right.version,
            right.updated_at,
            right.tombstone_blob_b64.is_some(),
            &right.writer_device_id,
        )
            .cmp(&(
                left.version,
                left.updated_at,
                left.tombstone_blob_b64.is_some(),
                &left.writer_device_id,
            ))
    });
    if records.len() > MAX_PARKED_PER_ITEM {
        records.truncate(MAX_PARKED_PER_ITEM);
    }
    save_parked_records_for_item(store, &wire.id, &records)
}

fn parked_is_superseded(
    parked: &SyncItemRecord,
    applied_version: i64,
    incoming_writer: &str,
    incoming_version: i64,
) -> bool {
    applied_version > parked.version
        || (incoming_writer == parked.writer_device_id && incoming_version >= parked.version)
}

fn clear_superseded_parked_records(
    store: &mut Store<'_>,
    parked_ids: &mut BTreeSet<String>,
    item_id: &str,
    applied_version: i64,
    incoming_writer: &str,
    incoming_version: i64,
) -> Result<(), DeviceSyncError> {
    if !parked_ids.contains(item_id) {
        return Ok(());
    }
    let mut records = parked_records(store, item_id)?;
    let before = records.len();
    records.retain(|parked| {
        !parked_is_superseded(parked, applied_version, incoming_writer, incoming_version)
    });
    if records.len() != before {
        save_parked_records_for_item(store, item_id, &records)?;
    }
    if records.is_empty() {
        parked_ids.remove(item_id);
    }
    Ok(())
}

/// Retries every parked undecryptable record in `store` via [`Store::merge_apply_detailed`].
///
/// Any record that now applies cleanly (or is superseded by another newly-applied record) is
/// removed from the parked index; records that remain undecryptable stay parked untouched.
///
/// # Errors
/// Returns [`DeviceSyncError::Store`] or [`DeviceSyncError::Audit`] on persistence/audit failures.
pub fn retry_parked_records(
    store: &mut Store<'_>,
    sink: Option<&dyn AuditSink>,
    _lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<MergeResult, DeviceSyncError> {
    let ids = load_parked_item_ids(store)?;
    if ids.is_empty() {
        return Ok(MergeResult {
            written: 0,
            skipped: 0,
        });
    }
    let mut written = 0;
    let mut skipped = 0;
    for id_str in ids {
        let records = parked_records(store, &id_str)?;
        if records.is_empty() {
            save_parked_records_for_item(store, &id_str, &[])?;
            continue;
        }
        let mut remaining = Vec::new();
        let mut applied_versions: Vec<(i64, String, i64)> = Vec::new();
        for wire in records {
            let Ok(sync_record) = decode_sync_item_record(&wire) else {
                continue;
            };
            match apply_decoded_record(
                store,
                sink,
                &wire.writer_device_id,
                &wire,
                &sync_record,
                None,
            )? {
                ApplyOneOutcome::Written(version) => {
                    written += 1;
                    applied_versions.push((version, wire.writer_device_id.clone(), wire.version));
                }
                ApplyOneOutcome::Unchanged(version) => {
                    applied_versions.push((version, wire.writer_device_id.clone(), wire.version));
                }
                ApplyOneOutcome::Parked => {
                    remaining.push(wire);
                }
                ApplyOneOutcome::Skipped => {
                    skipped += 1;
                }
            }
        }
        if !applied_versions.is_empty() {
            remaining.retain(|parked| {
                !applied_versions.iter().any(|(applied, writer, version)| {
                    parked_is_superseded(parked, *applied, writer, *version)
                })
            });
        }
        save_parked_records_for_item(store, &id_str, &remaining)?;
    }
    Ok(MergeResult { written, skipped })
}

fn decode_sync_item_record(item: &SyncItemRecord) -> Result<SyncRecord, DeviceSyncError> {
    let id = parse_item_id(&item.id)?;
    let blob = decode_b64(&item.blob_b64)?;
    let _ = parse_device_id(&item.writer_device_id)?;
    let signature = decode_b64(&item.signature_b64)?;
    if signature.is_empty() {
        return Err(DeviceSyncError::InvalidRecord);
    }
    // A live record must carry ciphertext; a deleted record must carry an empty blob.
    if !item.deleted && blob.is_empty() {
        return Err(DeviceSyncError::InvalidRecord);
    }
    if item.deleted && !blob.is_empty() {
        return Err(DeviceSyncError::InvalidRecord);
    }
    let tombstone_blob = item
        .tombstone_blob_b64
        .as_deref()
        .map(decode_b64)
        .transpose()?;
    let tombstone_signature = item
        .tombstone_signature_b64
        .as_deref()
        .map(decode_b64)
        .transpose()?;
    if tombstone_blob.as_deref().is_some_and(<[u8]>::is_empty)
        || tombstone_signature.as_deref().is_some_and(<[u8]>::is_empty)
    {
        return Err(DeviceSyncError::InvalidRecord);
    }
    Ok(SyncRecord {
        id,
        version: item.version,
        updated_at: item.updated_at,
        deleted: item.deleted,
        blob,
        writer_device_id: item.writer_device_id.clone(),
        signature,
        tombstone_blob,
        tombstone_signature,
    })
}

fn is_valid_age_ciphertext(bytes: &[u8]) -> bool {
    !bytes.is_empty() && age::Decryptor::new(bytes).is_ok()
}

fn record_has_valid_age_ciphertext(record: &SyncRecord) -> bool {
    if record.deleted {
        record
            .tombstone_blob
            .as_deref()
            .is_some_and(is_valid_age_ciphertext)
    } else {
        is_valid_age_ciphertext(&record.blob)
    }
}

enum ApplyOneOutcome {
    Written(i64),
    Unchanged(i64),
    Parked,
    Skipped,
}

fn apply_decoded_record(
    store: &mut Store<'_>,
    sink: Option<&dyn AuditSink>,
    sender_device_id: &str,
    wire: &SyncItemRecord,
    sync_record: &SyncRecord,
    parked_ids: Option<&mut BTreeSet<String>>,
) -> Result<ApplyOneOutcome, DeviceSyncError> {
    match store.merge_apply_detailed(sync_record) {
        Ok(report) => {
            if report.heads_dropped > 0 {
                if let Some(sink) = sink {
                    sink.append(&Record {
                        event: Event::ItemHeadsCapped,
                        principal: device_principal(sender_device_id),
                        item_id: Some(wire.id.clone()),
                        lease_id: None,
                        purpose_kind: Some(format!("dropped:{}", report.heads_dropped)),
                        approver: None,
                        denial_reason: None,
                    })?;
                }
            }
            let applied_version = report.version.value();
            match report.outcome {
                MergeApplyOutcome::Unchanged => {
                    if let Some(parked_ids) = parked_ids {
                        clear_superseded_parked_records(
                            store,
                            parked_ids,
                            &wire.id,
                            applied_version,
                            &wire.writer_device_id,
                            wire.version,
                        )?;
                    }
                    Ok(ApplyOneOutcome::Unchanged(applied_version))
                }
                MergeApplyOutcome::Stored => {
                    // Cache the writer's signature(s) only when the stored row actually reflects
                    // the incoming record verbatim. A live record preserved only as restorable
                    // under a higher-version legacy tombstone returns `Stored` while keeping the
                    // legacy tombstone's row and writer unchanged.
                    if let Some(row) = store
                        .sync_row(&sync_record.id)
                        .map_err(|_| DeviceSyncError::Store)?
                    {
                        if row.version == sync_record.version
                            && row.writer_device_id == sync_record.writer_device_id
                            && row.deleted == sync_record.deleted
                            && row.tombstone_blob == sync_record.tombstone_blob
                        {
                            store
                                .set_meta(
                                    &record_signature_key(&wire.id),
                                    &encode_record_signatures(
                                        sync_record.version,
                                        &sync_record.signature,
                                        sync_record.tombstone_signature.as_deref(),
                                    ),
                                )
                                .map_err(|_| DeviceSyncError::Store)?;
                        }
                    }
                    if let Some(parked_ids) = parked_ids {
                        clear_superseded_parked_records(
                            store,
                            parked_ids,
                            &wire.id,
                            applied_version,
                            &wire.writer_device_id,
                            wire.version,
                        )?;
                    }
                    Ok(ApplyOneOutcome::Written(applied_version))
                }
                MergeApplyOutcome::Resealed => {
                    // Locally re-sealed: clear any stale relayed signature so the next export
                    // seals under this device's identity.
                    store
                        .set_meta(&record_signature_key(&wire.id), &[])
                        .map_err(|_| DeviceSyncError::Store)?;
                    if let Some(parked_ids) = parked_ids {
                        clear_superseded_parked_records(
                            store,
                            parked_ids,
                            &wire.id,
                            applied_version,
                            &wire.writer_device_id,
                            wire.version,
                        )?;
                    }
                    Ok(ApplyOneOutcome::Written(applied_version))
                }
            }
        }
        // The writer is not an active device here (never introduced, or revoked) or its
        // signature/tombstone signature does not verify: skip the record and continue merging
        // the rest of the batch.
        Err(StoreError::SyncUnauthenticated) => Ok(ApplyOneOutcome::Skipped),
        Err(StoreError::Integrity) if record_has_valid_age_ciphertext(sync_record) => {
            // Writer authentication ran and succeeded inside `merge_apply_detailed` before age
            // decryption failed. This happens when a record was sealed before this device was
            // added to the recipient set: park it with its id so it is never overwritten or
            // treated as missing.
            if let Some(parked_ids) = parked_ids {
                park_undecryptable_record(store, wire)?;
                parked_ids.insert(wire.id.clone());
            }
            Ok(ApplyOneOutcome::Parked)
        }
        Err(StoreError::Integrity) => Err(DeviceSyncError::InvalidRecord),
        Err(_) => Err(DeviceSyncError::Store),
    }
}

/// Merges one batch into a recipient's store using causal multi-value merge after proving the
/// sender is approved.
///
/// The sender is authorized twice and both must hold: its device id must be an enrolled,
/// un-revoked row, and the batch must carry a valid Ed25519 signature from that row's enrolled
/// key over the records it contains. A known device id alone therefore authorizes nothing.
///
/// Unapproved and revoked senders are refused before any item is written. A batch that exceeds
/// [`MAX_SYNC_BATCH_BYTES`] or pushes the total vault item count past [`MAX_SYNC_ITEMS`] is
/// likewise refused atomically without mutating the store. Every incoming record is passed to
/// [`Store::merge_apply_detailed`]; `written` counts only records whose merge outcome is
/// `Stored` or `Resealed`. Authenticated records sealed before this device became a recipient are
/// parked with their item id instead of overwriting or failing the batch.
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
    apply_sync_batch_with_lock_and_sink(store, None, local_device_id, batch, &_lock)
}

/// Same as [`apply_sync_batch`] while appending [`Event::ItemHeadsCapped`] to `sink` whenever a
/// merge trims more than 16 concurrent heads.
pub fn apply_sync_batch_with_sink(
    home: &Path,
    store: &mut Store<'_>,
    sink: &dyn AuditSink,
    local_device_id: &str,
    batch: &VaultSyncV1,
) -> Result<MergeResult, DeviceSyncError> {
    let _lock = super::store_lock::acquire(home).map_err(|_| DeviceSyncError::Store)?;
    apply_sync_batch_with_lock_and_sink(store, Some(sink), local_device_id, batch, &_lock)
}

/// Same as [`apply_sync_batch`] but uses an already-held store lock.
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn apply_sync_batch_with_lock(
    store: &mut Store<'_>,
    local_device_id: &str,
    batch: &VaultSyncV1,
    lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<MergeResult, DeviceSyncError> {
    apply_sync_batch_with_lock_and_sink(store, None, local_device_id, batch, lock)
}

/// Same as [`apply_sync_batch_with_lock`] while optionally auditing [`Event::ItemHeadsCapped`].
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn apply_sync_batch_with_lock_and_sink(
    store: &mut Store<'_>,
    sink: Option<&dyn AuditSink>,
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

    let mut decoded = Vec::with_capacity(batch.items.len());
    let mut incoming_ids: BTreeSet<String> = BTreeSet::new();
    for item in &batch.items {
        let sync_record = decode_sync_item_record(item)?;
        incoming_ids.insert(item.id.clone());
        decoded.push((item, sync_record));
    }

    let mut existing_ids = load_tracked_item_ids(store)?;
    for id in store.all_item_ids().map_err(|_| DeviceSyncError::Store)? {
        existing_ids.insert(id.to_string());
    }
    let mut parked_ids = parked_item_ids(store)?;
    for id in &parked_ids {
        existing_ids.insert(id.clone());
    }
    let net_new = incoming_ids
        .iter()
        .filter(|id_str| !existing_ids.contains(*id_str))
        .count();
    if existing_ids.len().saturating_add(net_new) > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }

    let initial_tracked_len = existing_ids.len();
    let mut written = 0;
    let mut skipped = 0;
    for (wire, sync_record) in decoded {
        match apply_decoded_record(
            store,
            sink,
            &batch.sender_device_id,
            wire,
            &sync_record,
            Some(&mut parked_ids),
        )? {
            ApplyOneOutcome::Written(_) => {
                existing_ids.insert(wire.id.clone());
                written += 1;
            }
            ApplyOneOutcome::Unchanged(_) | ApplyOneOutcome::Parked => {
                existing_ids.insert(wire.id.clone());
            }
            ApplyOneOutcome::Skipped => {
                skipped += 1;
            }
        }
    }
    if written > 0 || existing_ids.len() != initial_tracked_len {
        save_existing_item_ids(store, &existing_ids)?;
    }
    Ok(MergeResult { written, skipped })
}

/// Applies individual signed [`SyncItemRecord`]s (such as records pulled from the encrypted
/// account mailbox) through the exact same causal merge and parked-record path as
/// [`apply_sync_batch_with_lock_and_sink`].
///
/// Each record is authenticated by its own `writer_device_id` and Ed25519 signature inside
/// `Store::merge_apply_detailed`; unapproved or revoked writers are skipped, authenticated
/// undecryptable records are parked without overwriting, and older replayed records are no-ops
/// via causal ancestors (no version filter).
///
/// Caller must hold `lock` for the store's home; do not nest lock acquisition.
pub fn apply_sync_item_records_with_lock_and_sink(
    store: &mut Store<'_>,
    sink: Option<&dyn AuditSink>,
    local_device_id: &str,
    items: &[SyncItemRecord],
    _lock: &super::store_lock::VaultStoreLockGuard,
) -> Result<MergeResult, DeviceSyncError> {
    let _ = parse_device_id(local_device_id)?;
    if items.len() > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }

    let mut decoded = Vec::with_capacity(items.len());
    let mut incoming_ids: BTreeSet<String> = BTreeSet::new();
    for item in items {
        let sync_record = decode_sync_item_record(item)?;
        incoming_ids.insert(item.id.clone());
        decoded.push((item, sync_record));
    }

    let mut existing_ids = load_tracked_item_ids(store)?;
    for id in store.all_item_ids().map_err(|_| DeviceSyncError::Store)? {
        existing_ids.insert(id.to_string());
    }
    let mut parked_ids = parked_item_ids(store)?;
    for id in &parked_ids {
        existing_ids.insert(id.clone());
    }
    let net_new = incoming_ids
        .iter()
        .filter(|id_str| !existing_ids.contains(*id_str))
        .count();
    if existing_ids.len().saturating_add(net_new) > MAX_SYNC_ITEMS {
        return Err(DeviceSyncError::ItemLimitReached);
    }

    let initial_tracked_len = existing_ids.len();
    let mut written = 0;
    let mut skipped = 0;
    for (wire, sync_record) in decoded {
        match apply_decoded_record(
            store,
            sink,
            &wire.writer_device_id,
            wire,
            &sync_record,
            Some(&mut parked_ids),
        )? {
            ApplyOneOutcome::Written(_) => {
                existing_ids.insert(wire.id.clone());
                written += 1;
            }
            ApplyOneOutcome::Unchanged(_) | ApplyOneOutcome::Parked => {
                existing_ids.insert(wire.id.clone());
            }
            ApplyOneOutcome::Skipped => {
                skipped += 1;
            }
        }
    }
    if written > 0 || existing_ids.len() != initial_tracked_len {
        save_existing_item_ids(store, &existing_ids)?;
    }
    Ok(MergeResult { written, skipped })
}
