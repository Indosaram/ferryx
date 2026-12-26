//! Device removal, lease revocation, and `PresenceDenied` tests.

use base64::engine::general_purpose::STANDARD as BASE64;
use keyferryx_core::lease::{issue, open_anchored, verify, Lease, LeaseInput, Purpose};
use keyferryx_core::presence::{PresenceError, ScriptedPresence};
use keyferryx_core::store::Store;

use super::tests::{
    approved_script, audit_and_guard, audit_tail, enroll_peer, fixture, join_for, new_item,
    sealed_record, signed_batch, TIMEOUT,
};
use super::types::{now_seconds, parse_device_id};
use super::*;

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
    let sas =
        request_device_join(&home_a, &mut store_a, join.clone(), &device_a.pubkeys()).unwrap();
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
        &sas,
    )
    .unwrap();
    let mut store_b = Store::open(
        &home_b,
        &device_b.identity,
        &[device_b.identity.recipient()],
    )
    .unwrap();
    enroll_peer(&mut store_b, &device_a, "a");
    enroll_peer(&mut store_b, &device_b, "b");
    for batch in &enrolled.batches {
        apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), batch).unwrap();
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

    let post_item = new_item("after-removal", "new-secret");
    let new_id = post_item.id.clone();
    store_a.add(&post_item).unwrap();
    let (_, _, _, _, blob) = store_a.sync_blob(&new_id).unwrap().unwrap();
    let sealed = signed_batch(
        &device_a,
        0,
        1,
        vec![sealed_record(
            SyncItemRecord {
                id: new_id.to_string(),
                version: 1,
                updated_at: 1,
                deleted: false,
                blob_b64: BASE64.encode(blob.unwrap()),
                writer_device_id: device_a.device_id(),
                signature_b64: String::new(),
                tombstone_blob_b64: None,
                tombstone_signature_b64: None,
            },
            &device_a,
        )],
    );
    apply_sync_batch(&home_b, &mut store_b, &device_b.device_id(), &sealed).unwrap();
    assert!(store_b.get(&new_id).is_err());

    let revoked_batch = VaultSyncV1 {
        sender_device_id: join.device_id.clone(),
        signature_b64: String::new(),
        ..sealed
    };
    assert_eq!(
        apply_sync_batch(&home_a, &mut store_a, &device_a.device_id(), &revoked_batch).unwrap_err(),
        DeviceSyncError::DeviceNotApproved
    );
}

#[test]
fn removal_revokes_a_recorded_non_canonical_principal_not_only_the_phantom_name() {
    let owner = fixture("rm-bound-owner");
    let peer = fixture("rm-bound-peer");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&peer, &[23_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let approve_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    approve_device_join(
        &mut store,
        &audit,
        &guard,
        &approve_ctx,
        &join.device_id,
        &sas,
    )
    .unwrap();

    // A capability mint may bind a device to a principal other than `device:<id>`; the lease is
    // then issued to that name. Without the binding index, removal would revoke only the
    // canonical string and leave this lease live: the phantom-principal bug.
    let minted = format!("agent:ferryx:{}", &join.device_id[..8]);
    bind_device_principal(&mut store, &join.device_id, &minted).unwrap();
    assert_eq!(
        device_principals(&store, &join.device_id).unwrap(),
        // Sorted, so the minted `agent:` name precedes the canonical `device:` one.
        vec![minted.clone(), device_principal(&join.device_id)]
    );

    let machine = keyferryx_core::service::broker::machine_id();
    let now = now_seconds().value();
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    let lease = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: uuid::Uuid::new_v4(),
        principal: minted.clone(),
        machine_id: machine.clone(),
        purpose: Purpose::BrowserFill {
            origin: "https://example.test".to_owned(),
        },
        issued_at: now,
        expires_at: now + 3600,
        max_uses: 3,
        nonce: [43; 16],
    })
    .unwrap();
    let token = issue(&owner.identity, &lease, &mut leases).unwrap();
    verify(&token, now, &machine, &minted, &mut leases).expect("lease valid before removal");
    drop(leases);

    // Each owner operation spends its own presence grant: the script is single-shot, so removal
    // gets a fresh approval instead of reusing the one enrollment consumed.
    let remove_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let removed = remove_device(&mut store, &audit, &guard, &remove_ctx, &join.device_id).unwrap();
    assert_eq!(
        removed.revoked_principals,
        vec![minted.clone(), device_principal(&join.device_id)]
    );
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    assert!(
        verify(&token, now, &machine, &minted, &mut leases).is_err(),
        "the minted principal must be revoked too"
    );
    drop(leases);
    // The binding dies with the device so a re-enrolled device cannot inherit it.
    assert_eq!(
        device_principals(&store, &join.device_id).unwrap(),
        vec![device_principal(&join.device_id)]
    );
}

#[test]
fn enrollment_binds_the_device_principal_so_removal_has_something_real_to_revoke() {
    let owner = fixture("rm-bind-owner");
    let peer = fixture("rm-bind-peer");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let join = join_for(&peer, &[29_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let approve_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    approve_device_join(
        &mut store,
        &audit,
        &guard,
        &approve_ctx,
        &join.device_id,
        &sas,
    )
    .unwrap();
    assert_eq!(
        device_principals(&store, &join.device_id).unwrap(),
        vec![device_principal(&join.device_id)]
    );
    let remove_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let removed = remove_device(&mut store, &audit, &guard, &remove_ctx, &join.device_id).unwrap();
    assert_eq!(
        removed.revoked_principals,
        vec![device_principal(&join.device_id)]
    );
}

#[test]
fn a_device_with_no_recorded_binding_still_reports_the_canonical_principal_as_revoked() {
    let owner = fixture("rm-unbound-owner");
    let peer = fixture("rm-unbound-peer");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    // Enrolled outside `approve_device_join`, the way a device added before the binding index
    // existed looks: the registry has the row, `DEVICE_PRINCIPALS_KEY` has nothing for it.
    enroll_peer(&mut store, &peer, "legacy");
    assert_eq!(
        device_principals(&store, &peer.device_id()).unwrap(),
        vec![device_principal(&peer.device_id())]
    );

    let principal = format!("device:{}", peer.device_id());
    let machine = keyferryx_core::service::broker::machine_id();
    let now = now_seconds().value();
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    let lease = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: uuid::Uuid::new_v4(),
        principal: principal.clone(),
        machine_id: machine.clone(),
        purpose: Purpose::BrowserFill {
            origin: "https://example.test".to_owned(),
        },
        issued_at: now,
        expires_at: now + 3600,
        max_uses: 3,
        nonce: [47; 16],
    })
    .unwrap();
    let token = issue(&owner.identity, &lease, &mut leases).unwrap();
    verify(&token, now, &machine, &principal, &mut leases).expect("lease valid before removal");
    drop(leases);

    let remove_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let removed =
        remove_device(&mut store, &audit, &guard, &remove_ctx, &peer.device_id()).unwrap();
    assert_eq!(removed.revoked_principals, vec![principal.clone()]);
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    assert!(
        verify(&token, now, &machine, &principal, &mut leases).is_err(),
        "the canonical name is the floor that makes removal meaningful without a binding"
    );
}

#[test]
fn the_host_cannot_remove_its_own_device_row() {
    let owner = fixture("rm-self-owner");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    enroll_peer(&mut store, &owner, "self");
    let context = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let error =
        remove_device(&mut store, &audit, &guard, &context, &owner.device_id()).unwrap_err();
    assert_eq!(error, DeviceSyncError::DeviceNotApproved);
    assert!(
        store
            .get_device(parse_device_id(&owner.device_id()).unwrap())
            .unwrap()
            .unwrap()
            .revoked_at
            .is_none(),
        "the host's own row must stay live: revoking it would retire its own principal"
    );
}

#[test]
fn remove_device_revokes_leases_audits_and_fails_closed_on_presence_denied() {
    let owner = fixture("rm-owner");
    let peer = fixture("rm-peer");
    let home = owner.root.path().join("home");
    let (audit, guard) = audit_and_guard(&home, &owner.identity);
    let mut store = Store::open(&home, &owner.identity, &[owner.identity.recipient()]).unwrap();
    let item = new_item("prod-token", "secret-prod");
    let item_id = item.id.clone();
    store.add(&item).unwrap();
    let join = join_for(&peer, &[19_u8; 32]);
    let sas = request_device_join(&home, &mut store, join.clone(), &owner.pubkeys()).unwrap();
    let approve_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    approve_device_join(
        &mut store,
        &audit,
        &guard,
        &approve_ctx,
        &join.device_id,
        &sas,
    )
    .unwrap();

    // Issue a live lease bound to the enrolled device principal.
    let principal = format!("device:{}", join.device_id);
    let machine = keyferryx_core::service::broker::machine_id();
    let now = now_seconds().value();
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    let lease = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: uuid::Uuid::new_v4(),
        principal: principal.clone(),
        machine_id: machine.clone(),
        purpose: Purpose::BrowserFill {
            origin: "https://example.test".to_owned(),
        },
        issued_at: now,
        expires_at: now + 3600,
        max_uses: 3,
        nonce: [42; 16],
    })
    .unwrap();
    let token = issue(&owner.identity, &lease, &mut leases).unwrap();
    verify(&token, now, &machine, &principal, &mut leases).expect("lease valid before removal");
    drop(leases);

    // Denied presence must fail closed without revoking device, lease, or emitting DeviceRevoked.
    let denied_presence = ScriptedPresence::new([Err(PresenceError::Denied)]);
    let denied_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &denied_presence,
        presence_timeout: TIMEOUT,
    };
    let err = remove_device(&mut store, &audit, &guard, &denied_ctx, &join.device_id).unwrap_err();
    assert_eq!(err, DeviceSyncError::PresenceDenied);
    assert_eq!(err.code(), "PRESENCE_DENIED");
    assert!(store
        .get_device(parse_device_id(&join.device_id).unwrap())
        .unwrap()
        .unwrap()
        .revoked_at
        .is_none());
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    verify(&token, now, &machine, &principal, &mut leases).expect("lease stays valid on denial");
    drop(leases);
    assert!(!audit_tail(&home)
        .iter()
        .any(|line| line.contains("\"device_revoked\"")));

    // Approved presence revokes lease, marks device revoked, returns rotation list, and audits.
    let ok_ctx = SyncContext {
        home: &home,
        identity: &owner.identity,
        presence: &approved_script(),
        presence_timeout: TIMEOUT,
    };
    let removed = remove_device(&mut store, &audit, &guard, &ok_ctx, &join.device_id).unwrap();
    assert_eq!(
        removed.rotated_items,
        vec![(item_id.to_string(), "prod-token".to_owned())]
    );
    assert!(store
        .get_device(parse_device_id(&join.device_id).unwrap())
        .unwrap()
        .unwrap()
        .revoked_at
        .is_some());
    let mut leases = open_anchored(&home, &owner.identity, &store).unwrap();
    assert!(
        verify(&token, now, &machine, &principal, &mut leases).is_err(),
        "device lease must be revoked"
    );
    drop(leases);
    let tail = audit_tail(&home);
    assert!(tail
        .iter()
        .any(|line| line.contains("\"device_revoked\"") && line.contains(&join.device_id)));
    assert!(audit.verify().unwrap().entries >= 2);
}
