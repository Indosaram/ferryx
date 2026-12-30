use std::collections::BTreeMap;

use rusqlite::{params, Connection};
use sha2::{Digest as _, Sha256};

use crate::{
    crypto,
    identity::{load_for_broker, DeviceId, Identity, MemoryStore},
    store::{
        codec::{self, SealedPayload},
        mvr::{
            legacy_rev, ItemAncestor, ItemContent, ItemHead, ItemState, Rev, MAX_ANCESTORS,
            MAX_HEADS,
        },
        Device, Item, ItemId, ItemKind, MergeApplyOutcome, ResolveMode, SecretString, Store,
        StoreError, SyncRecord, UnixSeconds,
    },
};

struct Replica {
    _home: tempfile::TempDir,
    identity: Identity,
    recipients: Vec<age::x25519::Recipient>,
    store_home: std::path::PathBuf,
}

impl Replica {
    fn new(identity: Identity, recipients: Vec<age::x25519::Recipient>) -> Self {
        let home = tempfile::tempdir().expect("tempdir");
        let store_home = home.path().to_path_buf();
        Self {
            _home: home,
            identity,
            recipients,
            store_home,
        }
    }

    fn open(&self) -> Store<'_> {
        Store::open(&self.store_home, &self.identity, &self.recipients).expect("open store")
    }

    fn enroll(&self, peer: &Identity, revoked: bool) {
        let mut store = self.open();
        store
            .add_device(&Device {
                device_id: peer.device_id(),
                x25519_recipient: peer.recipient(),
                ed25519_pub: peer.verifying_key().to_bytes(),
                name: "peer".to_owned(),
                added_at: UnixSeconds::new(0),
                revoked_at: revoked.then(|| UnixSeconds::new(1)),
            })
            .expect("enroll peer");
    }

    fn export_record(&self, id: &ItemId) -> Option<SyncRecord> {
        let store = self.open();
        let row = store.sync_row(id).expect("sync_row")?;
        let mut record = SyncRecord {
            id: row.id,
            version: row.version,
            updated_at: row.updated_at,
            deleted: row.deleted,
            blob: row.blob.unwrap_or_default(),
            writer_device_id: String::new(),
            signature: Vec::new(),
            tombstone_blob: row.tombstone_blob,
            tombstone_signature: None,
        };
        record.seal(&self.identity);
        Some(record)
    }
}

fn new_identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new()).expect("identity")
}

fn make_item(id: ItemId, title: &str, secret: &str) -> Item {
    Item {
        id,
        kind: ItemKind::Login,
        title: title.to_owned(),
        username: Some(SecretString::new("alice".to_owned())),
        secret: SecretString::new(secret.to_owned()),
        origin: Some("https://example.test".to_owned()),
        fields: BTreeMap::from([("note".to_owned(), SecretString::new("meta".to_owned()))]),
        tags: vec!["work".to_owned()],
        totp: Some(SecretString::new("JBSWY3DPEHPK3PXP".to_owned())),
    }
}

fn legacy_live_record(
    item: &Item,
    version: i64,
    updated_at: i64,
    recipients: &[age::x25519::Recipient],
    writer: &Identity,
) -> SyncRecord {
    let payload = SealedPayload::legacy(item);
    let blob = codec::seal_payload(&payload, recipients).expect("seal legacy payload");
    let mut record = SyncRecord {
        id: item.id.clone(),
        version,
        updated_at,
        deleted: false,
        blob,
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    };
    record.seal(writer);
    record
}

fn legacy_tombstone_record(
    id: &ItemId,
    version: i64,
    updated_at: i64,
    writer: &Identity,
) -> SyncRecord {
    let mut record = SyncRecord {
        id: id.clone(),
        version,
        updated_at,
        deleted: true,
        blob: Vec::new(),
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    };
    record.seal(writer);
    record
}

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut z = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.0 = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }
}

#[test]
fn rekey_never_beats_a_concurrent_edit() {
    // Given two synced replicas A and B sharing an item at v1.
    let id_c = new_identity();

    let run_order = |a_receives_first: bool| {
        let id_a = new_identity();
        let id_b = new_identity();
        let recipients = vec![id_a.recipient(), id_b.recipient()];
        let recipients_with_c = vec![id_a.recipient(), id_b.recipient(), id_c.recipient()];
        let replica_a = Replica::new(id_a, recipients.clone());
        let replica_b = Replica::new(id_b, recipients);
        replica_a.enroll(&replica_b.identity, false);
        replica_b.enroll(&replica_a.identity, false);

        let item_id = ItemId::new();
        let original = make_item(item_id.clone(), "original", "secret-1");
        replica_a.open().add(&original).expect("add");
        let initial_record = replica_a.export_record(&item_id).expect("export v1");
        assert_eq!(
            replica_b
                .open()
                .merge_apply(&initial_record)
                .expect("b receives v1"),
            MergeApplyOutcome::Stored
        );

        let before_rekey = replica_a
            .open()
            .debug_state(&item_id)
            .expect("state before rekey")
            .expect("present");

        // When A rekeys repeatedly (raising its version far above B's) while B edits concurrently.
        for _ in 0..5 {
            replica_a.open().rekey(&recipients_with_c).expect("rekey");
        }
        let after_rekey = replica_a
            .open()
            .debug_state(&item_id)
            .expect("state after rekey")
            .expect("present");
        assert_eq!(
            before_rekey, after_rekey,
            "rekey must change neither heads nor ancestors"
        );

        let edited = make_item(item_id.clone(), "edited-on-b", "secret-2");
        replica_b.open().update(&edited).expect("b edits");

        let rec_a = replica_a.export_record(&item_id).expect("export a");
        let rec_b = replica_b.export_record(&item_id).expect("export b");
        assert!(
            rec_a.version > rec_b.version,
            "rekeyed version must exceed concurrent edit version"
        );

        // Then regardless of merge order, B's concurrent edit wins and A's rekey never overwrites it.
        if a_receives_first {
            assert_eq!(
                replica_a.open().merge_apply(&rec_b).expect("a merges b"),
                MergeApplyOutcome::Resealed
            );
            let rec_a_merged = replica_a.export_record(&item_id).expect("export a merged");
            assert_eq!(
                replica_b
                    .open()
                    .merge_apply(&rec_a_merged)
                    .expect("b stores a merged"),
                MergeApplyOutcome::Stored
            );
        } else {
            assert_eq!(
                replica_b.open().merge_apply(&rec_a).expect("b merges a"),
                MergeApplyOutcome::Resealed
            );
            let rec_b_merged = replica_b.export_record(&item_id).expect("export b merged");
            assert_eq!(
                replica_a
                    .open()
                    .merge_apply(&rec_b_merged)
                    .expect("a stores b merged"),
                MergeApplyOutcome::Stored
            );
        }

        assert_eq!(replica_a.open().get(&item_id).expect("a get").item, edited);
        assert_eq!(replica_b.open().get(&item_id).expect("b get").item, edited);
    };

    run_order(true);
    run_order(false);
}

#[test]
fn revert_is_a_new_edit() {
    // Given replicas A, B, and C synced on v1 ("alpha").
    let id_a = new_identity();
    let id_b = new_identity();
    let id_c = new_identity();
    let recipients = vec![id_a.recipient(), id_b.recipient(), id_c.recipient()];
    let replica_a = Replica::new(id_a, recipients.clone());
    let replica_b = Replica::new(id_b, recipients.clone());
    let replica_c = Replica::new(id_c, recipients);
    for peer in [&replica_b.identity, &replica_c.identity] {
        replica_a.enroll(peer, false);
    }
    replica_b.enroll(&replica_a.identity, false);
    replica_c.enroll(&replica_a.identity, false);

    let item_id = ItemId::new();
    let alpha = make_item(item_id.clone(), "alpha", "s-alpha");
    let beta = make_item(item_id.clone(), "beta", "s-beta");

    replica_a.open().add(&alpha).expect("add alpha");
    let rev_1 = replica_a.open().item_versions(&item_id).expect("v1")[0].rev;
    let rec_1 = replica_a.export_record(&item_id).expect("rec 1");
    replica_b.open().merge_apply(&rec_1).expect("b gets v1");
    replica_c.open().merge_apply(&rec_1).expect("c gets v1");

    // When A edits to "beta" (synced to C) and then reverts back to "alpha".
    replica_a.open().update(&beta).expect("update beta");
    let rev_2 = replica_a.open().item_versions(&item_id).expect("v2")[0].rev;
    assert_ne!(rev_2, rev_1);
    let rec_2 = replica_a.export_record(&item_id).expect("rec 2");
    replica_c.open().merge_apply(&rec_2).expect("c gets v2");

    replica_a.open().update(&alpha).expect("revert to alpha");
    let versions_after_revert = replica_a.open().item_versions(&item_id).expect("v3");
    assert_eq!(versions_after_revert.len(), 1);
    let rev_3 = versions_after_revert[0].rev;
    assert_ne!(rev_3, rev_1, "revert must mint a fresh rev");
    assert_ne!(rev_3, rev_2);

    // Then both B (at v1) and C (at v2) converge cleanly to the reverted "alpha" with rev_3.
    let rec_3 = replica_a.export_record(&item_id).expect("rec 3");
    assert_eq!(
        replica_b
            .open()
            .merge_apply(&rec_3)
            .expect("b merges revert"),
        MergeApplyOutcome::Stored
    );
    assert_eq!(
        replica_c
            .open()
            .merge_apply(&rec_3)
            .expect("c merges revert"),
        MergeApplyOutcome::Stored
    );
    assert_eq!(replica_b.open().get(&item_id).expect("b get").item, alpha);
    assert_eq!(replica_c.open().get(&item_id).expect("c get").item, alpha);
    assert_eq!(
        replica_b.open().item_versions(&item_id).expect("b vers")[0].rev,
        rev_3
    );
    assert_eq!(
        replica_c.open().item_versions(&item_id).expect("c vers")[0].rev,
        rev_3
    );
}

#[test]
fn merge_is_order_independent() {
    // Part 1: 4 replicas, random edits/deletes/rekeys, two different delivery schedules.
    for seed in 1_u64..=12 {
        let mut rng = Rng(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        let identities: Vec<Identity> = (0..4).map(|_| new_identity()).collect();
        let recipients: Vec<age::x25519::Recipient> =
            identities.iter().map(Identity::recipient).collect();
        let item_id = ItemId::new();

        // Build one initial diverged 4-replica snapshot set.
        let replicas: Vec<Replica> = identities
            .into_iter()
            .map(|id| Replica::new(id, recipients.clone()))
            .collect();
        for i in 0..4 {
            for j in 0..4 {
                if i != j {
                    replicas[i].enroll(&replicas[j].identity, false);
                }
            }
        }
        replicas[0]
            .open()
            .add(&make_item(item_id.clone(), "seed", "s-0"))
            .expect("seed add");
        let seed_rec = replicas[0].export_record(&item_id).expect("seed rec");
        for replica in &replicas[1..] {
            replica.open().merge_apply(&seed_rec).expect("seed sync");
        }

        for step in 0..16 {
            let idx = rng.next_usize(4);
            match rng.next_usize(5) {
                0 | 1 => {
                    let edited = make_item(
                        item_id.clone(),
                        &format!("t-{seed}-{step}"),
                        &format!("s-{seed}-{step}"),
                    );
                    let _ = replicas[idx].open().update(&edited);
                }
                2 => {
                    let _ = replicas[idx].open().delete(&item_id);
                }
                3 => {
                    replicas[idx].open().rekey(&recipients).expect("rekey");
                }
                _ => {
                    let peer = rng.next_usize(4);
                    if peer != idx {
                        if let Some(rec) = replicas[peer].export_record(&item_id) {
                            replicas[idx]
                                .open()
                                .merge_apply(&rec)
                                .expect("partial sync");
                        }
                    }
                }
            }
        }

        let initial_records: Vec<SyncRecord> = replicas
            .iter()
            .map(|r| r.export_record(&item_id).expect("export diverged"))
            .collect();

        // Run gossip convergence under two different delivery orders over fresh stores holding
        // the exact same 4 initial states.
        let run_schedule = |order_seed: u64| -> (bool, Vec<ItemHead>, Vec<ItemAncestor>, usize) {
            let mut order_rng = Rng(order_seed);
            // Use the original 4 identities inside 4 fresh tempdirs so every replica decrypts
            // and signs with its real identity key.
            let dirs: Vec<tempfile::TempDir> =
                (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
            for i in 0..4 {
                let mut store =
                    Store::open(dirs[i].path(), &replicas[i].identity, &recipients).unwrap();
                for (j, peer) in replicas.iter().enumerate() {
                    if i != j {
                        store
                            .add_device(&Device {
                                device_id: peer.identity.device_id(),
                                x25519_recipient: peer.identity.recipient(),
                                ed25519_pub: peer.identity.verifying_key().to_bytes(),
                                name: format!("r{j}"),
                                added_at: UnixSeconds::new(0),
                                revoked_at: None,
                            })
                            .unwrap();
                    }
                }
                // Seed replica i with its exact initial state (self-enrolled temporarily or via
                // apply after enrolling self).
                store
                    .add_device(&Device {
                        device_id: replicas[i].identity.device_id(),
                        x25519_recipient: replicas[i].identity.recipient(),
                        ed25519_pub: replicas[i].identity.verifying_key().to_bytes(),
                        name: "self".to_owned(),
                        added_at: UnixSeconds::new(0),
                        revoked_at: None,
                    })
                    .unwrap();
                store.merge_apply(&initial_records[i]).unwrap();
            }

            let export = |idx: usize| -> SyncRecord {
                let store =
                    Store::open(dirs[idx].path(), &replicas[idx].identity, &recipients).unwrap();
                let row = store.sync_row(&item_id).unwrap().unwrap();
                let mut rec = SyncRecord {
                    id: row.id,
                    version: row.version,
                    updated_at: row.updated_at,
                    deleted: row.deleted,
                    blob: row.blob.unwrap_or_default(),
                    writer_device_id: String::new(),
                    signature: Vec::new(),
                    tombstone_blob: row.tombstone_blob,
                    tombstone_signature: None,
                };
                rec.seal(&replicas[idx].identity);
                rec
            };

            let mut pairs = Vec::new();
            for a in 0..4 {
                for b in 0..4 {
                    if a != b {
                        pairs.push((a, b));
                    }
                }
            }

            let mut reseals = 0_usize;
            for _round in 0..12 {
                // Fisher-Yates shuffle of delivery pairs.
                for i in (1..pairs.len()).rev() {
                    let j = order_rng.next_usize(i + 1);
                    pairs.swap(i, j);
                }
                let mut changed = false;
                for &(from, to) in &pairs {
                    let rec = export(from);
                    let mut store =
                        Store::open(dirs[to].path(), &replicas[to].identity, &recipients).unwrap();
                    match store.merge_apply(&rec).unwrap() {
                        MergeApplyOutcome::Unchanged => {}
                        MergeApplyOutcome::Stored => changed = true,
                        MergeApplyOutcome::Resealed => {
                            reseals += 1;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }

            // All 4 replicas within this schedule must have identical state.
            let states: Vec<(bool, ItemState)> = (0..4)
                .map(|i| {
                    Store::open(dirs[i].path(), &replicas[i].identity, &recipients)
                        .unwrap()
                        .debug_state(&item_id)
                        .unwrap()
                        .unwrap()
                })
                .collect();
            for state in &states[1..] {
                assert_eq!(state, &states[0], "all 4 replicas must converge");
            }
            let (deleted, state) = states.into_iter().next().unwrap();
            let live_heads = state
                .heads
                .into_iter()
                .filter(|head| head.content.is_some())
                .collect();
            (deleted, live_heads, state.ancestors, reseals)
        };

        let (del_1, live_1, anc_1, reseals_1) = run_schedule(seed * 101 + 1);
        let (del_2, live_2, anc_2, reseals_2) = run_schedule(seed * 101 + 2);
        assert!(reseals_1 <= 16, "reseals bounded (got {reseals_1})");
        assert!(reseals_2 <= 16, "reseals bounded (got {reseals_2})");
        assert_eq!(del_1, del_2);
        assert_eq!(live_1, live_2);
        assert_eq!(anc_1, anc_2);
    }

    // Part 2: >200 ancestors cap is order-independent.
    let mut anc_a = Vec::new();
    let mut anc_b = Vec::new();
    for i in 0..140_i64 {
        let mut r_a = [0_u8; 16];
        r_a[0] = 1;
        r_a[8..16].copy_from_slice(&i.to_be_bytes());
        anc_a.push(ItemAncestor {
            rev: Rev::from_bytes(r_a),
            content_hash: None,
            edited_at: 1_000 + i * 2,
            superseded_at_version: i + 1,
        });
        let mut r_b = [0_u8; 16];
        r_b[0] = 2;
        r_b[8..16].copy_from_slice(&i.to_be_bytes());
        anc_b.push(ItemAncestor {
            rev: Rev::from_bytes(r_b),
            content_hash: None,
            edited_at: 1_001 + i * 2,
            superseded_at_version: i + 1,
        });
    }
    let head_a = ItemHead {
        rev: Rev::from_bytes([9_u8; 16]),
        content: Some(ItemContent::from_item(&make_item(ItemId::new(), "a", "sa"))),
        edited_at: 5_000,
        writer: "w-a".to_owned(),
    };
    let state_a = ItemState::normalize(vec![head_a], anc_a).unwrap().0;
    let state_b = ItemState::normalize(Vec::new(), anc_b).unwrap().0;
    let (ab, _) = state_a.merge(&state_b).unwrap();
    let (ba, _) = state_b.merge(&state_a).unwrap();
    assert_eq!(ab, ba);
    assert_eq!(ab.ancestors.len(), MAX_ANCESTORS);
    assert_eq!(ab.ancestors[0].edited_at, 1_001 + 139 * 2);

    // Part 3: >16 concurrent heads cap is order-independent and reports dropped count.
    let mut heads_1 = Vec::new();
    let mut heads_2 = Vec::new();
    for i in 0..12_i64 {
        let mut r1 = [0_u8; 16];
        r1[0] = 10;
        r1[8..16].copy_from_slice(&i.to_be_bytes());
        heads_1.push(ItemHead {
            rev: Rev::from_bytes(r1),
            content: Some(ItemContent::from_item(&make_item(
                ItemId::new(),
                &format!("h1-{i}"),
                "s",
            ))),
            edited_at: 2_000 + i * 2,
            writer: "w1".to_owned(),
        });
        let mut r2 = [0_u8; 16];
        r2[0] = 20;
        r2[8..16].copy_from_slice(&i.to_be_bytes());
        heads_2.push(ItemHead {
            rev: Rev::from_bytes(r2),
            content: Some(ItemContent::from_item(&make_item(
                ItemId::new(),
                &format!("h2-{i}"),
                "s",
            ))),
            edited_at: 2_001 + i * 2,
            writer: "w2".to_owned(),
        });
    }
    let s1 = ItemState::normalize(heads_1, Vec::new()).unwrap().0;
    let s2 = ItemState::normalize(heads_2, Vec::new()).unwrap().0;
    let (m12, drop12) = s1.merge(&s2).unwrap();
    let (m21, drop21) = s2.merge(&s1).unwrap();
    assert_eq!(m12, m21);
    assert_eq!(m12.heads.len(), MAX_HEADS);
    assert_eq!(drop12, 8);
    assert_eq!(drop21, 8);

    // Part 4: duplicate legacy rev deduplication keeps greatest (editedAt, writer) for heads
    // and greatest supersededAtVersion for ancestors.
    let dup_content = ItemContent::from_item(&make_item(ItemId::new(), "legacy", "sec"));
    let dup_hash = dup_content.content_hash().unwrap();
    let dup_rev = legacy_rev(dup_hash, 4, "old-writer");
    let left_dup = ItemState {
        heads: vec![ItemHead {
            rev: dup_rev,
            content: Some(dup_content.clone()),
            edited_at: 100,
            writer: "dev-a".to_owned(),
        }],
        ancestors: vec![ItemAncestor {
            rev: Rev::from_bytes([7_u8; 16]),
            content_hash: Some(dup_hash),
            edited_at: 50,
            superseded_at_version: 3,
        }],
    };
    let right_dup = ItemState {
        heads: vec![ItemHead {
            rev: dup_rev,
            content: Some(dup_content),
            edited_at: 100,
            writer: "dev-z".to_owned(),
        }],
        ancestors: vec![ItemAncestor {
            rev: Rev::from_bytes([7_u8; 16]),
            content_hash: Some(dup_hash),
            edited_at: 50,
            superseded_at_version: 9,
        }],
    };
    let (lr, _) = left_dup.merge(&right_dup).unwrap();
    let (rl, _) = right_dup.merge(&left_dup).unwrap();
    assert_eq!(lr, rl);
    assert_eq!(lr.heads.len(), 1);
    assert_eq!(lr.heads[0].writer, "dev-z");
    assert_eq!(lr.ancestors.len(), 1);
    assert_eq!(lr.ancestors[0].superseded_at_version, 9);
}

#[test]
fn older_build_reads_new_item() {
    // Given an item written and updated by the new MVR store.
    let home = tempfile::tempdir().unwrap();
    let id = new_identity();
    let mut store = Store::open(home.path(), &id, &[id.recipient()]).unwrap();
    let item_id = ItemId::new();
    let first = make_item(item_id.clone(), "first", "secret-1");
    let second = make_item(item_id.clone(), "second", "secret-2");
    store.add(&first).unwrap();
    store.update(&second).unwrap();

    // When an older build decrypts the raw ciphertext and parses only the flat `Item` struct.
    let raw_blob = store.sync_blob(&item_id).unwrap().unwrap().4.unwrap();
    let plaintext = crypto::decrypt(&raw_blob, &id).expect("age decrypt");
    let old_build_item: Item =
        serde_json::from_slice(&plaintext).expect("older build deserializes flat Item");

    // Then every field mirrors the displayed head.
    assert_eq!(old_build_item, second);
}

#[test]
fn record_signature_preimage_unchanged() {
    // Given a deleted record signed both without and with a sealed tombstone payload.
    let writer = new_identity();
    let id = ItemId::new();
    let mut without_tombstone = SyncRecord {
        id: id.clone(),
        version: 17,
        updated_at: 1_700_000_017,
        deleted: true,
        blob: Vec::new(),
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: None,
        tombstone_signature: None,
    };
    without_tombstone.seal(&writer);

    let mut with_tombstone = SyncRecord {
        id: id.clone(),
        version: 17,
        updated_at: 1_700_000_017,
        deleted: true,
        blob: Vec::new(),
        writer_device_id: String::new(),
        signature: Vec::new(),
        tombstone_blob: Some(b"opaque-sealed-tombstone-ciphertext".to_vec()),
        tombstone_signature: None,
    };
    with_tombstone.seal(&writer);

    // Then the v1 record preimage is byte-identical to the legacy formula and signature matches.
    let mut expected_preimage = Vec::new();
    expected_preimage.extend_from_slice(b"keyferryx-sync-record-v1\0");
    expected_preimage.extend_from_slice(id.to_string().as_bytes());
    expected_preimage.push(0);
    expected_preimage.extend_from_slice(&17_i64.to_be_bytes());
    expected_preimage.extend_from_slice(&1_700_000_017_i64.to_be_bytes());
    expected_preimage.push(1);
    expected_preimage.extend_from_slice(&Sha256::digest(b""));
    expected_preimage.extend_from_slice(writer.device_id().to_string().as_bytes());

    assert_eq!(without_tombstone.preimage(), expected_preimage);
    assert_eq!(with_tombstone.preimage(), expected_preimage);
    assert_eq!(with_tombstone.signature, without_tombstone.signature);
    assert!(with_tombstone.tombstone_signature.is_some());

    // And stripping the tombstone for an older peer keeps the v1 signature valid on apply.
    let mut stripped = with_tombstone.clone();
    stripped.strip_tombstone();
    assert!(stripped.tombstone_blob.is_none());
    assert!(stripped.tombstone_signature.is_none());
    assert_eq!(stripped.signature, without_tombstone.signature);

    let receiver = Replica::new(new_identity(), Vec::new());
    let rec_id = receiver.identity.recipient();
    let mut store = Store::open(&receiver.store_home, &receiver.identity, &[rec_id]).unwrap();
    store
        .add_device(&Device {
            device_id: writer.device_id(),
            x25519_recipient: writer.recipient(),
            ed25519_pub: writer.verifying_key().to_bytes(),
            name: "writer".to_owned(),
            added_at: UnixSeconds::new(0),
            revoked_at: None,
        })
        .unwrap();
    assert_eq!(
        store.merge_apply(&stripped).expect("stripped verifies"),
        MergeApplyOutcome::Stored
    );
}

#[test]
fn revert_on_old_build_is_kept() {
    // Given a new device with v1 ("alpha") edited to v2 ("beta"), so "alpha" is in ancestors at sup=2.
    let new_dev = new_identity();
    let old_dev = new_identity();
    let recipients = vec![new_dev.recipient(), old_dev.recipient()];
    let replica = Replica::new(new_dev, recipients.clone());
    replica.enroll(&old_dev, false);

    let item_id = ItemId::new();
    let alpha = make_item(item_id.clone(), "alpha", "sec-alpha");
    let beta = make_item(item_id.clone(), "beta", "sec-beta");
    let v1 = replica.open().add(&alpha).unwrap();
    let v2 = replica.open().update(&beta).unwrap();

    // A stale legacy record matching the ancestor at or below supersededAtVersion adds nothing.
    let stale_legacy = legacy_live_record(&alpha, v1.value(), 1_700_000_001, &recipients, &old_dev);
    assert_eq!(
        replica.open().merge_apply(&stale_legacy).unwrap(),
        MergeApplyOutcome::Unchanged
    );
    assert_eq!(replica.open().item_versions(&item_id).unwrap().len(), 1);

    // A legacy record matching the current head adds nothing.
    let same_head_legacy =
        legacy_live_record(&beta, v2.value(), 1_700_000_002, &recipients, &old_dev);
    assert_eq!(
        replica.open().merge_apply(&same_head_legacy).unwrap(),
        MergeApplyOutcome::Unchanged
    );
    assert_eq!(replica.open().item_versions(&item_id).unwrap().len(), 1);

    // When an old build reverts to "alpha" at a higher version (v5 > supersededAtVersion=2),
    // it is kept as a new head with deterministic rev = H(contentHash, version, writer).
    let revert_legacy = legacy_live_record(&alpha, 5, 1_700_000_005, &recipients, &old_dev);
    assert_eq!(
        replica.open().merge_apply(&revert_legacy).unwrap(),
        MergeApplyOutcome::Resealed
    );
    let versions = replica.open().item_versions(&item_id).unwrap();
    assert_eq!(versions.len(), 2);
    let expected_rev = legacy_rev(
        ItemContent::from_item(&alpha).content_hash().unwrap(),
        5,
        &old_dev.device_id().to_string(),
    );
    assert!(versions.iter().any(|v| v.rev == expected_rev));
    assert!(versions.iter().any(|v| v.title.as_deref() == Some("alpha")));
    assert!(versions.iter().any(|v| v.title.as_deref() == Some("beta")));

    // Replaying the same legacy revert is idempotent (adds nothing).
    assert_eq!(
        replica.open().merge_apply(&revert_legacy).unwrap(),
        MergeApplyOutcome::Unchanged
    );
}

#[test]
fn legacy_tombstone_deletes_and_is_restorable() {
    // Given two new devices A and B sharing an item with an older build O.
    let id_a = new_identity();
    let id_b = new_identity();
    let id_o = new_identity();
    let recipients = vec![id_a.recipient(), id_b.recipient(), id_o.recipient()];
    let replica_a = Replica::new(id_a, recipients.clone());
    let replica_b = Replica::new(id_b, recipients.clone());
    replica_a.enroll(&replica_b.identity, false);
    replica_a.enroll(&id_o, false);
    replica_b.enroll(&replica_a.identity, false);
    replica_b.enroll(&id_o, false);

    let item_id = ItemId::new();
    let original = make_item(item_id.clone(), "important", "sec-important");
    let v1 = replica_a.open().add(&original).unwrap();
    let original_rev = replica_a.open().item_versions(&item_id).unwrap()[0].rev;
    let rec_v1 = replica_a.export_record(&item_id).unwrap();
    replica_b.open().merge_apply(&rec_v1).unwrap();

    // A legacy tombstone at or below local version is ignored.
    let low_tombstone = legacy_tombstone_record(&item_id, v1.value(), 1_700_000_001, &id_o);
    assert_eq!(
        replica_a.open().merge_apply(&low_tombstone).unwrap(),
        MergeApplyOutcome::Unchanged
    );
    assert_eq!(replica_a.open().get(&item_id).unwrap().item, original);

    // A legacy tombstone above local version is stored as is (never re-sealed), shows deleted,
    // and keeps local heads sealed on this device as restorable.
    let high_tombstone = legacy_tombstone_record(&item_id, 5, 1_700_000_005, &id_o);
    assert_eq!(
        replica_a.open().merge_apply(&high_tombstone).unwrap(),
        MergeApplyOutcome::Stored
    );
    let row = replica_a.open().sync_row(&item_id).unwrap().unwrap();
    assert_eq!(row.version, 5);
    assert!(row.deleted);
    assert!(row.blob.is_none());
    assert!(row.tombstone_blob.is_none());
    assert!(matches!(
        replica_a.open().get(&item_id),
        Err(StoreError::NotFound)
    ));
    assert!(replica_a.open().list().unwrap().is_empty());

    let restorable = replica_a.open().item_versions(&item_id).unwrap();
    assert_eq!(restorable.len(), 1);
    assert_eq!(restorable[0].rev, original_rev);
    assert!(restorable[0].deleted);
    assert!(restorable[0].restorable);
    assert_eq!(restorable[0].title.as_deref(), Some("important"));

    // A legacy live record at or below the legacy tombstone version stays deleted and keeps its
    // content as a restorable head too.
    let stale_live = make_item(item_id.clone(), "stale-legacy", "sec-stale");
    let stale_rec = legacy_live_record(&stale_live, 4, 1_700_000_004, &recipients, &id_o);
    assert_eq!(
        replica_a.open().merge_apply(&stale_rec).unwrap(),
        MergeApplyOutcome::Stored
    );
    assert!(matches!(
        replica_a.open().get(&item_id),
        Err(StoreError::NotFound)
    ));
    let restorable = replica_a.open().item_versions(&item_id).unwrap();
    assert_eq!(restorable.len(), 2);
    assert!(restorable.iter().all(|v| v.deleted && v.restorable));

    // Two new devices joined by an old one never loop when exchanging records around the
    // legacy tombstone.
    assert_eq!(
        replica_b.open().merge_apply(&high_tombstone).unwrap(),
        MergeApplyOutcome::Stored
    );
    let b_tomb = replica_b.export_record(&item_id).unwrap();
    assert!(b_tomb.tombstone_blob.is_none());
    assert_eq!(
        replica_a.open().merge_apply(&b_tomb).unwrap(),
        MergeApplyOutcome::Unchanged
    );

    // Restoring is an owner edit and creates a head with a fresh rev.
    let restored_version = replica_a
        .open()
        .restore_item(&item_id, original_rev)
        .expect("restore");
    assert!(restored_version.value() > 5);
    assert_eq!(replica_a.open().get(&item_id).unwrap().item, original);
    let restored_versions = replica_a.open().item_versions(&item_id).unwrap();
    assert_eq!(restored_versions.len(), 1);
    assert!(!restored_versions[0].deleted);
    assert!(!restored_versions[0].restorable);
    assert_ne!(
        restored_versions[0].rev, original_rev,
        "restoring must mint a fresh rev"
    );
}

#[test]
fn tampered_tombstone_digest_or_signature_refused_with_sync_unauthenticated() {
    // Given an active device A that deletes an item and produces a signed sealed tombstone.
    let id_a = new_identity();
    let id_b = new_identity();
    let id_c = new_identity();
    let recipients = vec![id_a.recipient(), id_b.recipient()];
    let replica_a = Replica::new(id_a, recipients.clone());
    let replica_b = Replica::new(id_b, recipients);
    replica_b.enroll(&replica_a.identity, false);
    replica_b.enroll(&id_c, false);

    let item_id = ItemId::new();
    replica_a
        .open()
        .add(&make_item(item_id.clone(), "victim", "sec"))
        .unwrap();
    replica_a.open().delete(&item_id).unwrap();
    let valid = replica_a.export_record(&item_id).unwrap();
    assert!(valid.tombstone_blob.is_some());
    assert!(valid.tombstone_signature.is_some());

    // 1. Tampered tombstone_blob byte (digest mismatch).
    let mut bad_blob = valid.clone();
    bad_blob.tombstone_blob.as_mut().unwrap()[0] ^= 0x01;
    assert!(matches!(
        replica_b.open().merge_apply(&bad_blob),
        Err(StoreError::SyncUnauthenticated)
    ));

    // 2. Tampered tombstone_signature byte.
    let mut bad_sig = valid.clone();
    bad_sig.tombstone_signature.as_mut().unwrap()[0] ^= 0x80;
    assert!(matches!(
        replica_b.open().merge_apply(&bad_sig),
        Err(StoreError::SyncUnauthenticated)
    ));

    // 3. Missing tombstone_signature with tombstone_blob present.
    let mut missing_sig = valid.clone();
    missing_sig.tombstone_signature = None;
    assert!(matches!(
        replica_b.open().merge_apply(&missing_sig),
        Err(StoreError::SyncUnauthenticated)
    ));

    // 4. Orphan tombstone_signature with tombstone_blob stripped.
    let mut orphan_sig = valid.clone();
    orphan_sig.tombstone_blob = None;
    assert!(matches!(
        replica_b.open().merge_apply(&orphan_sig),
        Err(StoreError::SyncUnauthenticated)
    ));

    // 5. Tombstone signature made by a different enrolled device.
    let mut wrong_signer = valid.clone();
    wrong_signer.tombstone_signature = Some(
        id_c.sign(&wrong_signer.tombstone_preimage().unwrap())
            .to_bytes()
            .to_vec(),
    );
    assert!(matches!(
        replica_b.open().merge_apply(&wrong_signer),
        Err(StoreError::SyncUnauthenticated)
    ));

    // 6. Sealed tombstone attached to a non-deleted record.
    let mut on_live = valid.clone();
    on_live.deleted = false;
    on_live.blob = b"fake".to_vec();
    on_live.seal(&replica_a.identity);
    assert!(matches!(
        replica_b.open().merge_apply(&on_live),
        Err(StoreError::SyncUnauthenticated)
    ));

    // Untampered record applies cleanly.
    assert_eq!(
        replica_b.open().merge_apply(&valid).unwrap(),
        MergeApplyOutcome::Stored
    );
}

#[test]
fn forward_schema_migration_adds_tombstone_blob_column() {
    // Given a pre-migration database with only the legacy 5-column `items` table and user_version 0.
    let home = tempfile::tempdir().unwrap();
    let id = new_identity();
    let item_id = ItemId::new();
    let legacy_item = make_item(item_id.clone(), "pre-migration", "sec-old");
    let legacy_blob = codec::seal_payload(&SealedPayload::legacy(&legacy_item), &[id.recipient()])
        .expect("seal legacy");

    {
        let conn = Connection::open(home.path().join("vault.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE items (
                id TEXT PRIMARY KEY,
                version INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                deleted INTEGER NOT NULL DEFAULT 0,
                blob BLOB
            );
            CREATE TABLE devices (
                device_id TEXT PRIMARY KEY,
                x25519_recipient TEXT NOT NULL,
                ed25519_pub BLOB NOT NULL,
                name TEXT NOT NULL,
                added_at INTEGER NOT NULL,
                revoked_at INTEGER
            );
            CREATE TABLE meta (
                key TEXT PRIMARY KEY,
                value BLOB NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (id, version, updated_at, deleted, blob) VALUES (?1, 1, 100, 0, ?2)",
            params![item_id.to_string(), legacy_blob],
        )
        .unwrap();
    }

    // When opened by the new Store.
    let mut store = Store::open(home.path(), &id, &[id.recipient()]).unwrap();

    // Then the schema migrated forward, the legacy item reads, and deleting populates tombstone_blob.
    let user_version: i64 = store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(user_version, 2);
    assert_eq!(store.get(&item_id).unwrap().item, legacy_item);
    store.delete(&item_id).unwrap();
    let row = store.sync_row(&item_id).unwrap().unwrap();
    assert!(row.deleted);
    assert!(row.blob.is_none());
    assert!(row.tombstone_blob.is_some());
}

#[test]
fn compact_base64_encoding_used_for_revs_and_hashes() {
    let home = tempfile::tempdir().unwrap();
    let id = new_identity();
    let mut store = Store::open(home.path(), &id, &[id.recipient()]).unwrap();
    let item_id = ItemId::new();
    let first = make_item(item_id.clone(), "one", "sec-1");
    let second = make_item(item_id.clone(), "two", "sec-2");
    store.add(&first).unwrap();
    store.update(&second).unwrap();

    let raw_blob = store.sync_blob(&item_id).unwrap().unwrap().4.unwrap();
    let plaintext = crypto::decrypt(&raw_blob, &id).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&plaintext).unwrap();

    let heads = json["heads"].as_array().expect("heads array");
    assert_eq!(heads.len(), 1);
    let head_rev = heads[0]["rev"]
        .as_str()
        .expect("rev must be compact base64 string, not JSON byte array");
    assert_eq!(head_rev.len(), 22);
    assert!(heads[0]["editedAt"].is_i64());
    assert!(heads[0]["writer"].is_string());

    let ancestors = json["ancestors"].as_array().expect("ancestors array");
    assert_eq!(ancestors.len(), 1);
    let anc_rev = ancestors[0]["rev"]
        .as_str()
        .expect("ancestor rev must be compact base64 string");
    assert_eq!(anc_rev.len(), 22);
    let content_hash = ancestors[0]["contentHash"]
        .as_str()
        .expect("contentHash must be compact base64 string");
    assert_eq!(content_hash.len(), 43);
    assert!(ancestors[0]["editedAt"].is_i64());
    assert!(ancestors[0]["supersededAtVersion"].is_i64());
}

#[test]
fn owner_edit_keeps_other_concurrent_heads_until_resolved() {
    let id_a = new_identity();
    let id_b = new_identity();
    let recipients = vec![id_a.recipient(), id_b.recipient()];
    let replica_a = Replica::new(id_a, recipients.clone());
    let replica_b = Replica::new(id_b, recipients);
    replica_a.enroll(&replica_b.identity, false);
    replica_b.enroll(&replica_a.identity, false);

    let item_id = ItemId::new();
    replica_a
        .open()
        .add(&make_item(item_id.clone(), "base", "s0"))
        .unwrap();
    let v1 = replica_a.export_record(&item_id).unwrap();
    replica_b.open().merge_apply(&v1).unwrap();

    replica_a
        .open()
        .update(&make_item(item_id.clone(), "branch-a", "sa"))
        .unwrap();
    replica_b
        .open()
        .update(&make_item(item_id.clone(), "branch-b", "sb"))
        .unwrap();
    let rec_b = replica_b.export_record(&item_id).unwrap();
    assert_eq!(
        replica_a.open().merge_apply(&rec_b).unwrap(),
        MergeApplyOutcome::Resealed
    );
    let before = replica_a.open().item_versions(&item_id).unwrap();
    assert_eq!(before.len(), 2);
    let displayed_rev = before[0].rev;
    let other_rev = before[1].rev;

    // Editing the displayed head moves only that head to ancestors; the other head stays.
    replica_a
        .open()
        .update(&make_item(item_id.clone(), "edited-branch", "se"))
        .unwrap();
    let after = replica_a.open().item_versions(&item_id).unwrap();
    assert_eq!(after.len(), 2);
    assert!(after.iter().all(|v| v.rev != displayed_rev));
    assert!(after.iter().any(|v| v.rev == other_rev));

    // Resolving with One removes the other concurrent head.
    let keep_rev = after[0].rev;
    let outcome = replica_a
        .open()
        .resolve_item(&item_id, keep_rev, ResolveMode::One)
        .unwrap();
    assert!(outcome.created_ids.is_empty());
    assert_eq!(replica_a.open().item_versions(&item_id).unwrap().len(), 1);
}

#[test]
fn delete_loses_to_concurrent_live_edit_and_sealed_tombstone_suppresses_stale_peer() {
    let id_a = new_identity();
    let id_b = new_identity();
    let id_c = new_identity();
    let recipients = vec![id_a.recipient(), id_b.recipient(), id_c.recipient()];
    let replica_a = Replica::new(id_a, recipients.clone());
    let replica_b = Replica::new(id_b, recipients.clone());
    let replica_c = Replica::new(id_c, recipients);
    for (r, peers) in [
        (&replica_a, [&replica_b.identity, &replica_c.identity]),
        (&replica_b, [&replica_a.identity, &replica_c.identity]),
        (&replica_c, [&replica_a.identity, &replica_b.identity]),
    ] {
        for peer in peers {
            r.enroll(peer, false);
        }
    }

    let item_id = ItemId::new();
    replica_a
        .open()
        .add(&make_item(item_id.clone(), "shared", "s0"))
        .unwrap();
    let v1 = replica_a.export_record(&item_id).unwrap();
    replica_b.open().merge_apply(&v1).unwrap();
    replica_c.open().merge_apply(&v1).unwrap();

    // A deletes (sealed tombstone carrying H1 in ancestors).
    replica_a.open().delete(&item_id).unwrap();
    let tomb_a = replica_a.export_record(&item_id).unwrap();
    assert!(tomb_a.deleted);
    assert!(tomb_a.tombstone_blob.is_some());

    // Stale peer C (still holding H1) receives the sealed tombstone and becomes deleted.
    assert_eq!(
        replica_c.open().merge_apply(&tomb_a).unwrap(),
        MergeApplyOutcome::Stored
    );
    assert!(matches!(
        replica_c.open().get(&item_id),
        Err(StoreError::NotFound)
    ));
    // A stale peer's live copy does not resurrect it on A.
    let stale = replica_b.export_record(&item_id).unwrap();
    assert_eq!(
        replica_a.open().merge_apply(&stale).unwrap(),
        MergeApplyOutcome::Unchanged
    );
    assert!(matches!(
        replica_a.open().get(&item_id),
        Err(StoreError::NotFound)
    ));

    // Concurrent edit on B beats A's delete on both replicas.
    let edited = make_item(item_id.clone(), "survived", "s-live");
    replica_b.open().update(&edited).unwrap();
    let edit_b = replica_b.export_record(&item_id).unwrap();

    assert_eq!(
        replica_a.open().merge_apply(&edit_b).unwrap(),
        MergeApplyOutcome::Resealed
    );
    assert_eq!(replica_a.open().get(&item_id).unwrap().item, edited);
    let rec_a_live = replica_a.export_record(&item_id).unwrap();
    assert_eq!(
        replica_b.open().merge_apply(&rec_a_live).unwrap(),
        MergeApplyOutcome::Stored
    );
    assert_eq!(replica_b.open().get(&item_id).unwrap().item, edited);
}
