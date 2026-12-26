//! Batch size bound and cumulative vault item-limit tests for `vault::device_sync`.

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::store::{ItemId, Store};

use super::tests::{
    encrypted_legacy_record, enroll_peer, fixture, legacy_tombstone_record, new_item,
    new_item_with_id, sealed_record, signed_batch,
};
use super::*;

#[test]
fn batch_larger_than_one_mib_is_refused() {
    let owner = fixture("oversize");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &owner, "owner");
    let id = ItemId::new();
    let blob = BASE64.encode(vec![42_u8; MAX_SYNC_BATCH_BYTES + 1]);
    let batch = signed_batch(
        &owner,
        0,
        1,
        vec![SyncItemRecord {
            id: id.to_string(),
            version: 1,
            updated_at: 1,
            deleted: false,
            blob_b64: blob,
            writer_device_id: owner.device_id(),
            signature_b64: String::new(),
            tombstone_blob_b64: None,
            tombstone_signature_b64: None,
        }],
    );
    let error = apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap_err();
    assert_eq!(error, DeviceSyncError::BatchTooLarge);
    assert!(store.sync_blob(&id).unwrap().is_none());
    assert_eq!(
        pack_batches(&owner.identity, batch.items).unwrap_err(),
        DeviceSyncError::BatchTooLarge
    );
}

#[test]
fn cumulative_batches_exceeding_item_limit_refuse_second_batch_atomically() {
    let owner = fixture("item-cap-owner");
    let sender = fixture("item-cap-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");

    let recipients = [owner.identity.recipient()];
    let make_tombstones = |count: usize| -> Vec<SyncItemRecord> {
        (0..count)
            .map(|_| legacy_tombstone_record(&ItemId::new(), 1, 1, &sender))
            .collect()
    };

    let live_id = ItemId::new();
    let mut first_items = Vec::with_capacity(2_600);
    first_items.push(encrypted_legacy_record(
        &new_item_with_id(live_id.clone(), "live-0", "secret-v1"),
        1,
        1,
        &recipients,
        &sender,
    ));
    first_items.extend(make_tombstones(2_599));
    let first_batch = signed_batch(&sender, 0, 2, first_items);
    let merged = apply_sync_batch(&home, &mut store, &owner.device_id(), &first_batch).unwrap();
    assert_eq!(merged.written, 2_600);

    let overflow_items = make_tombstones(2_401);
    let overflow_batch = signed_batch(&sender, 1, 2, overflow_items.clone());
    let err = apply_sync_batch(&home, &mut store, &owner.device_id(), &overflow_batch).unwrap_err();
    assert_eq!(err, DeviceSyncError::ItemLimitReached);
    assert_eq!(err.code(), "SYNC_ITEM_LIMIT");
    for record in &overflow_items {
        let id = ItemId::try_from(record.id.clone()).unwrap();
        assert!(
            store.sync_blob(&id).unwrap().is_none(),
            "overflow batch must not leave partial writes"
        );
    }

    let exact_batch = signed_batch(&sender, 1, 2, make_tombstones(2_400));
    assert_eq!(
        apply_sync_batch(&home, &mut store, &owner.device_id(), &exact_batch)
            .unwrap()
            .written,
        2_400
    );
    let updated_existing = encrypted_legacy_record(
        &new_item_with_id(live_id, "live-0", "secret-v2"),
        2,
        2,
        &recipients,
        &sender,
    );
    let update_batch = signed_batch(&sender, 0, 1, vec![updated_existing]);
    assert_eq!(
        apply_sync_batch(&home, &mut store, &owner.device_id(), &update_batch)
            .unwrap()
            .written,
        1
    );
}

#[test]
fn pack_batches_stays_within_one_mib_across_multi_digit_batch_counts() {
    let owner = fixture("pack-owner");
    let sender = fixture("pack-sender");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");

    let recipients = [owner.identity.recipient()];
    // `age` adds a small random-length GREASE stanza per encryption, so size each pair directly
    // against `MAX_SYNC_BATCH_BYTES` and tune the final 0..=60 bytes via `updated_at`/`version`
    // digits (re-signing without re-encrypting) so every pair lands on `MAX_SYNC_BATCH_BYTES`
    // deterministically with zero flake.
    let make_exact_pair = || -> (SyncItemRecord, SyncItemRecord) {
        let mut first = encrypted_legacy_record(
            &new_item("packed", &"x".repeat(392_200)),
            1,
            1,
            &recipients,
            &sender,
        );
        let mut second_len = 392_200_usize;
        let target_len = MAX_SYNC_BATCH_BYTES - 30;
        for _ in 0..128 {
            let mut second = encrypted_legacy_record(
                &new_item("packed", &"x".repeat(second_len)),
                1,
                1,
                &recipients,
                &sender,
            );
            let wire_len = serde_json::to_vec(&signed_batch(
                &sender,
                0,
                1,
                vec![first.clone(), second.clone()],
            ))
            .unwrap()
            .len();
            if wire_len <= MAX_SYNC_BATCH_BYTES {
                let slack = MAX_SYNC_BATCH_BYTES - wire_len;
                if slack <= 60 {
                    let d1 = slack.min(15);
                    let d2 = (slack - d1).min(15);
                    let d3 = (slack - d1 - d2).min(15);
                    let d4 = slack - d1 - d2 - d3;
                    first.updated_at = 10_i64.pow(u32::try_from(d1).unwrap());
                    second.updated_at = 10_i64.pow(u32::try_from(d2).unwrap());
                    first.version = 10_i64.pow(u32::try_from(d3).unwrap());
                    second.version = 10_i64.pow(u32::try_from(d4).unwrap());
                    let first = sealed_record(first, &sender);
                    let second = sealed_record(second, &sender);
                    assert_eq!(
                        serde_json::to_vec(&signed_batch(
                            &sender,
                            0,
                            1,
                            vec![first.clone(), second.clone()],
                        ))
                        .unwrap()
                        .len(),
                        MAX_SYNC_BATCH_BYTES
                    );
                    return (first, second);
                }
                second_len += ((target_len.saturating_sub(wire_len)).max(4) * 3) / 4;
            } else {
                let excess = wire_len - target_len;
                second_len = second_len.saturating_sub(((excess + 4) * 3) / 4);
            }
        }
        panic!("could not construct exact 1 MiB encrypted sync pair");
    };

    let mut records = Vec::with_capacity(20);
    for _ in 0..10 {
        let (a, b) = make_exact_pair();
        records.push(a);
        records.push(b);
    }
    let batches = pack_batches(&sender.identity, records).unwrap();
    assert!(
        batches.len() >= 10,
        "expected >= 10 batches, got {}",
        batches.len()
    );
    for batch in &batches {
        let wire_len = serde_json::to_vec(batch).unwrap().len();
        assert!(
            wire_len <= MAX_SYNC_BATCH_BYTES,
            "packed batch exceeded 1 MiB: {wire_len}"
        );
        apply_sync_batch(&home, &mut store, &owner.device_id(), batch).unwrap();
    }
}
