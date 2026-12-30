use std::time::Duration;

use serde_json::json;

use super::*;

#[test]
fn backoff_doubles_from_the_interval_and_stops_at_the_cap() {
    assert_eq!(backoff(1), SYNC_INTERVAL);
    assert_eq!(backoff(2), SYNC_INTERVAL * 2);
    assert_eq!(backoff(3), SYNC_INTERVAL * 4);
    assert_eq!(backoff(30), MAX_BACKOFF);
    assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    assert!(MAX_BACKOFF >= Duration::from_secs(60));
}

#[test]
fn a_revoked_host_row_is_recognised_and_an_active_one_is_not() {
    let rows = json!([
        { "deviceId": "a", "revokedAt": null },
        { "deviceId": "b", "revokedAt": 1_700_000_000 },
    ]);
    assert!(!device_revoked(&rows, "a"));
    assert!(device_revoked(&rows, "b"));
    assert!(!device_revoked(&rows, "missing"));
}

#[test]
fn links_round_trip_and_an_unreadable_file_reads_as_empty() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(load_links(home.path()), Links::default());
    let mut links = Links::default();
    links.hosts.insert(
        "host-1".to_owned(),
        HostLink {
            host_device_id: "device-1".to_owned(),
            generation: "3".to_owned(),
            removed: true,
        },
    );
    save_links(home.path(), &links).unwrap();
    assert_eq!(load_links(home.path()), links);
    std::fs::write(home.path().join(LINKS_FILE), b"{not json").unwrap();
    assert_eq!(load_links(home.path()), Links::default());
}

#[test]
fn a_failure_schedules_a_retry_and_a_success_clears_it() {
    let host = "auto-sync-test-host";
    record(host, Err("HOST_UNSUPPORTED".to_owned()));
    assert!(!is_due(host));
    {
        let hosts = coordinator().hosts.lock().unwrap();
        let state = hosts.get(host).unwrap();
        assert_eq!(state.last_error.as_deref(), Some("HOST_UNSUPPORTED"));
        assert_eq!(state.failures, 1);
    }
    record(host, Ok(()));
    assert!(is_due(host));
    let hosts = coordinator().hosts.lock().unwrap();
    let state = hosts.get(host).unwrap();
    assert!(state.last_error.is_none());
    assert!(state.last_sync_at_ms.is_some());
}

#[tokio::test]
async fn sync_now_clears_every_backoff() {
    let host = "auto-sync-now-host";
    record(host, Err("TIMEOUT".to_owned()));
    assert!(!is_due(host));
    let home = tempfile::tempdir().unwrap();
    let reply = try_dispatch(home.path(), "sync.now", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, json!({ "ok": true }));
    assert!(is_due(host));
    assert!(try_dispatch(home.path(), "items.list", None)
        .await
        .is_none());
}

#[test]
fn capability_probing_gates_causal_sync_on_host_and_signed_intro() {
    assert!(!capabilities_include(
        &json!({ "capabilities": ["vaultSyncV1"] }),
        VAULT_CAUSAL_CAPABILITY
    ));
    assert!(capabilities_include(
        &json!({ "capabilities": ["vaultSyncV1", "vaultCausalV1"] }),
        VAULT_CAUSAL_CAPABILITY
    ));
    assert!(!capabilities_include(&json!({}), VAULT_CAUSAL_CAPABILITY));

    let legacy_intro = VaultDeviceIntroV1 {
        sender_device_id: "dev-1".to_owned(),
        devices: Vec::new(),
        signature_b64: String::new(),
        capabilities: None,
    };
    assert!(!intro_supports_causal(&legacy_intro));

    let causal_intro = VaultDeviceIntroV1 {
        capabilities: Some(vec!["vaultSyncV1".to_owned(), "vaultCausalV1".to_owned()]),
        ..legacy_intro
    };
    assert!(intro_supports_causal(&causal_intro));
}

fn test_identity() -> keyferryx_core::identity::Identity {
    let store = keyferryx_core::identity::MemoryStore::default();
    keyferryx_core::identity::load_for_broker(&store, keyferryx_core::identity::DeviceId::new())
        .unwrap()
}

fn test_item(
    id: keyferryx_core::store::ItemId,
    title: &str,
    secret: &str,
) -> keyferryx_core::store::Item {
    keyferryx_core::store::Item {
        id,
        kind: keyferryx_core::store::ItemKind::ApiKey,
        title: title.to_owned(),
        username: None,
        secret: keyferryx_core::store::SecretString::new(secret.to_owned()),
        origin: None,
        fields: std::collections::BTreeMap::new(),
        tags: Vec::new(),
        totp: None,
    }
}

fn test_enroll(
    store: &mut keyferryx_core::store::Store<'_>,
    identity: &keyferryx_core::identity::Identity,
    name: &str,
) {
    store
        .add_device(&keyferryx_core::store::Device {
            device_id: identity.device_id(),
            x25519_recipient: identity.recipient(),
            ed25519_pub: identity.verifying_key().to_bytes(),
            name: name.to_owned(),
            added_at: keyferryx_core::store::UnixSeconds::new(1_700_000_000),
            revoked_at: None,
        })
        .unwrap();
}

#[test]
fn fast_push_digest_matches_full_snapshot_digest_across_live_tombstone_relayed_and_parked() {
    let owner_id = test_identity();
    let peer_id = test_identity();
    let own_dev = owner_id.device_id().to_string();
    let dir = tempfile::tempdir().unwrap();
    let home_owner = dir.path().join("owner");
    let home_peer = dir.path().join("peer");
    let home_peer_only = dir.path().join("peer-only");
    let shared = [owner_id.recipient(), peer_id.recipient()];

    let mut store_owner =
        keyferryx_core::store::Store::open(&home_owner, &owner_id, &shared).unwrap();
    let mut store_peer = keyferryx_core::store::Store::open(&home_peer, &peer_id, &shared).unwrap();
    test_enroll(&mut store_owner, &owner_id, "owner");
    test_enroll(&mut store_owner, &peer_id, "peer");
    test_enroll(&mut store_peer, &owner_id, "owner");
    test_enroll(&mut store_peer, &peer_id, "peer");

    // 1) Local live item + local deleted tombstone on owner.
    let local_live = keyferryx_core::store::ItemId::new();
    let local_del = keyferryx_core::store::ItemId::new();
    store_owner
        .add(&test_item(local_live.clone(), "local-live", "s1"))
        .unwrap();
    store_owner
        .add(&test_item(local_del.clone(), "local-del", "s2"))
        .unwrap();
    store_owner.delete(&local_del).unwrap();

    // 2) Relayed live item + relayed tombstone from peer.
    let relayed_live = keyferryx_core::store::ItemId::new();
    let relayed_del = keyferryx_core::store::ItemId::new();
    store_peer
        .add(&test_item(relayed_live.clone(), "relayed-live", "s3"))
        .unwrap();
    store_peer
        .add(&test_item(relayed_del.clone(), "relayed-del", "s4"))
        .unwrap();
    store_peer.delete(&relayed_del).unwrap();
    let peer_batches =
        crate::device_sync::build_sync_batches(&home_peer, &mut store_peer, &peer_id).unwrap();
    for batch in &peer_batches {
        crate::device_sync::apply_sync_batch(&home_owner, &mut store_owner, &own_dev, batch)
            .unwrap();
    }

    // 3) Undecryptable parked item sealed only to peer.
    let mut store_peer_only =
        keyferryx_core::store::Store::open(&home_peer_only, &peer_id, &[peer_id.recipient()])
            .unwrap();
    test_enroll(&mut store_peer_only, &peer_id, "peer");
    let parked_id = keyferryx_core::store::ItemId::new();
    store_peer_only
        .add(&test_item(parked_id.clone(), "parked", "hidden"))
        .unwrap();
    let parked_batches =
        crate::device_sync::build_sync_batches(&home_peer_only, &mut store_peer_only, &peer_id)
            .unwrap();
    for batch in &parked_batches {
        crate::device_sync::apply_sync_batch(&home_owner, &mut store_owner, &own_dev, batch)
            .unwrap();
    }

    // Verify exact SHA-256 parity for both causal = true and causal = false.
    for peer_supports_causal in [true, false] {
        let lock = crate::store_lock::acquire(&home_owner).unwrap();
        let batches = crate::device_sync::build_sync_batches_for_peer_with_lock(
            &mut store_owner,
            &owner_id,
            peer_supports_causal,
            &lock,
        )
        .unwrap();
        drop(lock);

        let items: Vec<_> = batches
            .iter()
            .flat_map(|batch| {
                batch.items.iter().map(|item| {
                    (
                        &item.id,
                        item.version,
                        &item.writer_device_id,
                        item.deleted,
                        item.tombstone_blob_b64.is_some(),
                    )
                })
            })
            .collect();
        let expected = digest(&json!({ "causal": peer_supports_causal, "items": items }));
        let fast = fast_push_digest_from_home(&home_owner, &own_dev, peer_supports_causal);
        assert_eq!(
            fast,
            Some(expected),
            "fast_push_digest_from_home must match full snapshot digest byte-for-byte (causal={peer_supports_causal})"
        );
    }

    // Verify load_item_versions_readonly returns all 4 non-parked items with exact metadata.
    let versions = load_item_versions_readonly(&home_owner).unwrap();
    assert_eq!(versions.len(), 4);
    assert!(!versions.get(&local_live.to_string()).unwrap().2);
    assert!(versions.get(&local_del.to_string()).unwrap().2);
    assert_eq!(
        versions.get(&relayed_live.to_string()).unwrap().1,
        peer_id.device_id().to_string()
    );
    assert!(versions.get(&relayed_del.to_string()).unwrap().2);
}

#[test]
fn fast_push_digest_and_readonly_versions_fail_closed_on_missing_or_corrupt_db() {
    let dir = tempfile::tempdir().unwrap();
    assert!(fast_push_digest_from_home(dir.path(), "dev-1", true).is_none());
    assert!(load_item_versions_readonly(dir.path()).is_none());

    let owner_id = test_identity();
    let home = dir.path().join("corrupt");
    let mut store =
        keyferryx_core::store::Store::open(&home, &owner_id, &[owner_id.recipient()]).unwrap();
    assert!(fast_push_digest_from_home(&home, "", true).is_none());

    store
        .set_meta(
            crate::device_sync::PARKED_ITEM_INDEX_KEY,
            b"{not valid json",
        )
        .unwrap();
    assert!(
        fast_push_digest_from_home(&home, &owner_id.device_id().to_string(), true).is_none(),
        "corrupt parked index must fall back cleanly to None instead of panicking"
    );
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_fast_push_digest_vs_full_snapshot() {
    let owner_id = test_identity();
    let own_dev = owner_id.device_id().to_string();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("bench");
    let mut store =
        keyferryx_core::store::Store::open(&home, &owner_id, &[owner_id.recipient()]).unwrap();
    test_enroll(&mut store, &owner_id, "owner");
    for idx in 0..300_usize {
        store
            .add(&test_item(
                keyferryx_core::store::ItemId::new(),
                &format!("item-{idx}"),
                &format!("secret-payload-{idx}"),
            ))
            .unwrap();
    }

    let t_full = Instant::now();
    let lock = crate::store_lock::acquire(&home).unwrap();
    let batches = crate::device_sync::build_sync_batches_for_peer_with_lock(
        &mut store, &owner_id, true, &lock,
    )
    .unwrap();
    drop(lock);
    let items: Vec<_> = batches
        .iter()
        .flat_map(|batch| {
            batch.items.iter().map(|item| {
                (
                    &item.id,
                    item.version,
                    &item.writer_device_id,
                    item.deleted,
                    item.tombstone_blob_b64.is_some(),
                )
            })
        })
        .collect();
    let full_digest = digest(&json!({ "causal": true, "items": items }));
    let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

    let t_fast = Instant::now();
    let fast_digest = fast_push_digest_from_home(&home, &own_dev, true).unwrap();
    let fast_ms = t_fast.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(fast_digest, full_digest);
    println!(
        "10WH_BENCH vault.win4.fast_push_digest_300 full_ms={full_ms:.2} fast_ms={fast_ms:.2} speedup={:.1}x",
        full_ms / fast_ms.max(0.001)
    );
}
