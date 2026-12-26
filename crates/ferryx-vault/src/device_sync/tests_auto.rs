//! Machine-pairing enrollment, device introductions, empty-vault joins and skipped records.

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::store::Store;

use super::tests::{
    audit_and_guard, encrypted_legacy_record, enroll_peer, fixture, join_for, new_item,
    signed_batch, Fixture,
};
use super::types::DirectAuditSink;
use super::*;

fn open(fixture: &Fixture) -> (std::path::PathBuf, Store<'_>) {
    let home = fixture.root.path().join("home");
    let store = open_authorized_store(&home, &fixture.identity).unwrap();
    (home, store)
}

fn auto_enroll(host: &Fixture, joiner: &Fixture) -> Result<(), DeviceSyncError> {
    let (home, mut store) = open(host);
    let (audit, guard) = audit_and_guard(&home, &host.identity);
    let sink = DirectAuditSink {
        audit: &audit,
        guard: &guard,
    };
    let lock = crate::store_lock::acquire(&home).unwrap();
    auto_enroll_device_with_lock(
        &mut store,
        &sink,
        &host.identity,
        &join_for(joiner, &[9_u8; 32]),
        &lock,
    )
}

fn introduce(receiver: &Fixture, intro: &VaultDeviceIntroV1) -> IntroductionResult {
    let (home, mut store) = open(receiver);
    let (audit, guard) = audit_and_guard(&home, &receiver.identity);
    let sink = DirectAuditSink {
        audit: &audit,
        guard: &guard,
    };
    let lock = crate::store_lock::acquire(&home).unwrap();
    apply_device_introduction_with_lock(&mut store, &sink, &home, &receiver.identity, intro, &lock)
        .unwrap()
}

fn introduction_of(sender: &Fixture) -> VaultDeviceIntroV1 {
    let (_home, store) = open(sender);
    build_device_introduction(&store, &sender.identity).unwrap()
}

fn active_ids(fixture: &Fixture) -> Vec<String> {
    let (_home, store) = open(fixture);
    store
        .list_devices()
        .unwrap()
        .into_iter()
        .filter(|device| device.revoked_at.is_none())
        .map(|device| device.device_id.to_string())
        .collect()
}

#[test]
fn a_paired_machine_enrolls_without_a_code_and_a_retry_is_a_no_op() {
    let host = fixture("auto-host");
    let joiner = fixture("auto-joiner");
    auto_enroll(&host, &joiner).unwrap();
    auto_enroll(&host, &joiner).unwrap();
    assert_eq!(active_ids(&host), vec![joiner.device_id()]);
}

#[test]
fn a_device_the_owner_removed_is_not_enrolled_again_by_pairing() {
    let host = fixture("auto-removed-host");
    let joiner = fixture("auto-removed-joiner");
    auto_enroll(&host, &joiner).unwrap();
    {
        let (home, mut store) = open(&host);
        let (audit, guard) = audit_and_guard(&home, &host.identity);
        let context = SyncContext {
            home: &home,
            identity: &host.identity,
            presence: &super::tests::approved_script(),
            presence_timeout: super::tests::TIMEOUT,
        };
        remove_device(&mut store, &audit, &guard, &context, &joiner.device_id()).unwrap();
    }
    assert_eq!(
        auto_enroll(&host, &joiner).unwrap_err(),
        DeviceSyncError::DeviceNotApproved
    );
    assert!(active_ids(&host).is_empty());
}

#[test]
fn a_join_naming_the_host_itself_is_refused() {
    let host = fixture("auto-self");
    assert_eq!(
        auto_enroll(&host, &host).unwrap_err(),
        DeviceSyncError::InvalidRecord
    );
}

#[test]
fn an_empty_vault_still_answers_with_one_signed_batch() {
    let host = fixture("empty-vault");
    let (home, mut store) = open(&host);
    let batches = build_sync_batches(&home, &mut store, &host.identity).unwrap();
    assert_eq!(batches.len(), 1);
    assert!(batches[0].items.is_empty());
    batches[0].verify(&host.public).unwrap();
}

/// Hub A enrolls on B and on C. B writes an item after that. Through introductions C learns B,
/// accepts B's record relayed by A unchanged, and can decrypt it.
#[test]
fn an_item_written_on_one_spoke_reaches_another_spoke_through_the_hub() {
    let hub = fixture("mesh-hub");
    let spoke_b = fixture("mesh-b");
    let spoke_c = fixture("mesh-c");
    auto_enroll(&spoke_b, &hub).unwrap();
    auto_enroll(&spoke_c, &hub).unwrap();
    {
        let (_home, mut store) = open(&hub);
        enroll_peer(&mut store, &spoke_b, "b");
        enroll_peer(&mut store, &spoke_c, "c");
    }

    assert_eq!(introduce(&spoke_c, &introduction_of(&hub)).added, 1);
    assert_eq!(introduce(&spoke_b, &introduction_of(&hub)).added, 1);
    assert!(active_ids(&spoke_c).contains(&spoke_b.device_id()));

    let item = new_item("from-b", "spoke-b-secret");
    let item_id = item.id.clone();
    let from_b = {
        let (home, mut store) = open(&spoke_b);
        store.add(&item).unwrap();
        build_sync_batches(&home, &mut store, &spoke_b.identity).unwrap()
    };
    let relayed = {
        let (home, mut store) = open(&hub);
        for batch in &from_b {
            assert_eq!(
                apply_sync_batch(&home, &mut store, &hub.device_id(), batch)
                    .unwrap()
                    .written,
                1
            );
        }
        build_sync_batches(&home, &mut store, &hub.identity).unwrap()
    };
    let (home_c, mut store_c) = open(&spoke_c);
    for batch in &relayed {
        let merged = apply_sync_batch(&home_c, &mut store_c, &spoke_c.device_id(), batch).unwrap();
        assert_eq!(merged.skipped, 0);
    }
    assert_eq!(
        store_c.get(&item_id).unwrap().item.secret.expose_secret(),
        "spoke-b-secret"
    );
}

#[test]
fn a_revocation_travels_with_the_introduction_and_a_local_removal_is_final() {
    let hub = fixture("revoke-hub");
    let spoke = fixture("revoke-spoke");
    let other = fixture("revoke-other");
    auto_enroll(&spoke, &hub).unwrap();
    {
        let (_home, mut store) = open(&hub);
        enroll_peer(&mut store, &other, "other");
    }
    assert_eq!(introduce(&spoke, &introduction_of(&hub)).added, 1);
    {
        let (home, mut store) = open(&hub);
        let (audit, guard) = audit_and_guard(&home, &hub.identity);
        let context = SyncContext {
            home: &home,
            identity: &hub.identity,
            presence: &super::tests::approved_script(),
            presence_timeout: super::tests::TIMEOUT,
        };
        remove_device(&mut store, &audit, &guard, &context, &other.device_id()).unwrap();
    }
    assert_eq!(introduce(&spoke, &introduction_of(&hub)).revoked, 1);
    assert!(!active_ids(&spoke).contains(&other.device_id()));

    let mut stale = introduction_of(&hub);
    for device in &mut stale.devices {
        device.revoked = false;
    }
    stale.sign(&hub.identity).unwrap();
    assert_eq!(introduce(&spoke, &stale).added, 0);
    assert!(!active_ids(&spoke).contains(&other.device_id()));
}

#[test]
fn an_introduction_from_an_unknown_or_forged_sender_changes_nothing() {
    let receiver = fixture("intro-receiver");
    let stranger = fixture("intro-stranger");
    let peer = fixture("intro-peer");
    let intro = introduction_of(&stranger);
    let (home, mut store) = open(&receiver);
    let (audit, guard) = audit_and_guard(&home, &receiver.identity);
    let sink = DirectAuditSink {
        audit: &audit,
        guard: &guard,
    };
    let lock = crate::store_lock::acquire(&home).unwrap();
    assert_eq!(
        apply_device_introduction_with_lock(
            &mut store,
            &sink,
            &home,
            &receiver.identity,
            &intro,
            &lock
        )
        .unwrap_err(),
        DeviceSyncError::DeviceNotApproved
    );
    enroll_peer(&mut store, &stranger, "stranger");
    let mut forged = intro;
    forged.devices.push(IntroducedDevice {
        device_id: peer.device_id(),
        x25519_recipient: peer.recipient.clone(),
        ed25519_pub_b64: BASE64.encode(peer.public),
        name: "planted".to_owned(),
        revoked: false,
        capabilities: None,
    });
    assert_eq!(
        apply_device_introduction_with_lock(
            &mut store,
            &sink,
            &home,
            &receiver.identity,
            &forged,
            &lock
        )
        .unwrap_err(),
        DeviceSyncError::SignatureInvalid
    );
    assert_eq!(store.list_devices().unwrap().len(), 1);
}

#[test]
fn a_record_from_a_writer_unknown_here_is_skipped_and_the_rest_merges() {
    let owner = fixture("skip-owner");
    let sender = fixture("skip-sender");
    let unknown = fixture("skip-unknown");
    let home = owner.root.path().join("home");
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &sender, "sender");
    let recipients = [owner.identity.recipient()];
    let record = |writer: &Fixture| {
        encrypted_legacy_record(
            &new_item("from-writer", "secret-val"),
            1,
            1,
            &recipients,
            writer,
        )
    };
    let batch = signed_batch(&sender, 0, 1, vec![record(&unknown), record(&sender)]);
    let merged = apply_sync_batch(&home, &mut store, &owner.device_id(), &batch).unwrap();
    assert_eq!((merged.written, merged.skipped), (1, 1));
}

#[test]
fn signed_capability_lists_are_sent_only_to_causal_peers_and_verified() {
    let hub = fixture("cap-hub");
    let spoke_a = fixture("cap-a");
    let spoke_b = fixture("cap-b");
    auto_enroll(&spoke_a, &hub).unwrap();
    auto_enroll(&spoke_b, &hub).unwrap();
    {
        let (_home, mut store) = open(&hub);
        enroll_peer(&mut store, &spoke_a, "a");
        enroll_peer(&mut store, &spoke_b, "b");
    }

    // Legacy peer intro omits `capabilities` on both `VaultDeviceIntroV1` and `IntroducedDevice`.
    let legacy_intro = {
        let (_home, store) = open(&hub);
        build_device_introduction_for_peer(&store, &hub.identity, false).unwrap()
    };
    assert!(legacy_intro.capabilities.is_none());
    assert!(legacy_intro
        .devices
        .iter()
        .all(|d| d.capabilities.is_none()));
    let legacy_json = serde_json::to_string(&legacy_intro).unwrap();
    assert!(!legacy_json.contains("capabilities"));

    // Causal peer intro carries a signed capability list.
    let causal_intro = {
        let (_home, store) = open(&hub);
        build_device_introduction_for_peer(&store, &hub.identity, true).unwrap()
    };
    assert!(causal_intro
        .capabilities
        .as_deref()
        .is_some_and(|caps| caps.iter().any(|c| c == VAULT_CAUSAL_CAPABILITY)));

    // Tampering with capabilities breaks the Ed25519 signature.
    let mut tampered = causal_intro.clone();
    tampered.capabilities = Some(vec![VAULT_SYNC_CAPABILITY.to_owned()]);
    assert_eq!(
        tampered.verify(&hub.public).unwrap_err(),
        DeviceSyncError::SignatureInvalid
    );

    // Valid causal intro is recorded on the receiver.
    introduce(&spoke_a, &causal_intro);
    let (_home_a, store_a) = open(&spoke_a);
    assert!(device_supports_causal(&store_a, &hub.device_id()).unwrap());
    assert!(device_capabilities(&store_a, &hub.device_id())
        .unwrap()
        .contains(&VAULT_CAUSAL_CAPABILITY.to_owned()));
}
