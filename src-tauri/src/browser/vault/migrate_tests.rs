use std::path::Path;
use std::time::Instant;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::lease::{Lease, LeaseError, LeaseInput, Purpose};
use keyferryx_core::presence::{PresenceError, PresenceMethod};
use keyferryx_core::store::Store;

use crate::browser::agent::authority::AuthorityState;
use crate::browser::agent::{ApprovalResolution, ControllerId, GrantScope};

use super::agent_fill::{
    browser_fill_login, AgentFillContext, AgentFillError, LeaseVerification, VerifiedLease,
};
use super::keystore::MemoryKeyStore;
use super::migrate::{open_or_migrate_with_owner, MigrationStatus, MIGRATION_FAILED};
use super::origin::canonicalize_origin;
use super::store::{SaveKind, VaultError, VaultStore, STORE_FILE};
use super::test_broker::TestBroker;

fn test_identity() -> (MemoryStore, DeviceId) {
    (MemoryStore::default(), DeviceId::new())
}

fn load_identity(mem: &MemoryStore, device: DeviceId) -> Identity {
    load_for_broker(mem, device).expect("in-memory identity loads")
}

struct ExpectedLogin {
    id: String,
    origin: String,
    username: String,
    password: String,
}

fn seed_fifty_legacy_logins(dir: &Path, keystore: &MemoryKeyStore) -> Vec<ExpectedLogin> {
    let legacy = VaultStore::open(dir, keystore).expect("legacy store opens");
    let mut expected = Vec::with_capacity(50);
    for idx in 0..50usize {
        let origin = if idx % 5 == 0 {
            format!("http://intranet-{idx}.test:{}", 8000 + idx)
        } else {
            format!("https://service-{idx}.example.com")
        };
        let username = if idx == 7 {
            String::new()
        } else {
            format!("user-{idx}@example.com")
        };
        let password = format!("S3cr3t-pw-{idx}-!@#");
        let saved = legacy
            .save(&origin, &username, &password)
            .expect("legacy login saves");
        expected.push(ExpectedLogin {
            id: saved.id,
            origin: saved.origin,
            username,
            password,
        });
    }
    expected
}

fn paired_controller(state: &mut AuthorityState, now: Instant) -> ControllerId {
    let id = ControllerId::generate();
    let secret = "test-controller-secret-0123456789abcdef0123";
    let approval = state
        .request_pairing(id, "qa-agent", secret, now)
        .expect("pairing requested");
    state
        .resolve(approval, ApprovalResolution::ApproveOnce, now)
        .expect("pairing approved");
    id
}

fn migrated_backups(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("vault.json.migrated-")
        })
        .map(|entry| entry.path())
        .collect()
}

#[test]
fn fifty_item_legacy_vault_migrates_through_the_broker_with_one_presence_and_readonly_backup() {
    // Given: a 50-item legacy vault.json and a broker that approves 1 + 50 presence checks: one
    // for the migration's import, one per later reveal. A per-login migration would run out.
    let legacy_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let legacy_keystore = MemoryKeyStore::default();
    let expected = seed_fifty_legacy_logins(legacy_dir.path(), &legacy_keystore);
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let original_bytes = std::fs::read(&legacy_path).unwrap();
    let broker = TestBroker::start_with(home.path(), vec![Ok(PresenceMethod::Scripted); 51]);

    // When: first-open migration runs
    let outcome = open_or_migrate_with_owner(
        legacy_dir.path(),
        Box::new(broker.clone()),
        &legacy_keystore,
    )
    .expect("migration succeeds");

    // Then: one owner import stored all 50, vault.json is backed up 0400, the key is kept
    let backup_path = match outcome.status {
        MigrationStatus::Migrated {
            migrated_count,
            backup_path,
        } => {
            assert_eq!(migrated_count, 50);
            backup_path
        }
        other => panic!("expected Migrated, got {other:?}"),
    };
    assert!(outcome.store.is_unified());
    let listed = outcome.store.list(None);
    assert_eq!(listed.len(), 50);
    for item in &expected {
        assert!(
            listed
                .iter()
                .any(|l| l.origin == item.origin && l.username == item.username),
            "{} is missing after migration",
            item.id
        );
    }
    assert!(
        !legacy_path.exists(),
        "vault.json must be renamed after verification"
    );
    assert_eq!(std::fs::read(&backup_path).unwrap(), original_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&backup_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o400, "renamed backup must be mode 0400 on unix");
    }
    assert_eq!(
        legacy_keystore.slots.lock().len(),
        1,
        "legacy keystore key must never be deleted"
    );

    // Passwords round-trip through the broker's presence-gated reveal, using the 50 approvals
    // the import did not spend.
    let store = outcome.store;
    for item in &expected {
        let id = &store
            .list(None)
            .into_iter()
            .find(|l| l.origin == item.origin && l.username == item.username)
            .unwrap()
            .id
            .clone();
        let credential = store.credential(id).unwrap();
        assert_eq!(credential.password.as_str(), item.password);
    }

    // Reopening finds no legacy file and imports nothing again
    let second = open_or_migrate_with_owner(
        legacy_dir.path(),
        Box::new(broker.clone()),
        &legacy_keystore,
    )
    .expect("reopen succeeds");
    assert_eq!(second.status, MigrationStatus::NoLegacyStore);
    assert_eq!(second.store.list(None).len(), 50);
}

#[test]
fn corrupted_record_in_legacy_vault_sends_nothing_to_the_broker_and_keeps_legacy_fallback() {
    let legacy_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let legacy_keystore = MemoryKeyStore::default();
    let expected = seed_fifty_legacy_logins(legacy_dir.path(), &legacy_keystore);
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&legacy_path).unwrap()).unwrap();
    let corrupted_id = json["items"][24]["id"].as_str().unwrap().to_owned();
    let byte = json["items"][24]["record"]["ciphertext"][0]
        .as_u64()
        .unwrap();
    json["items"][24]["record"]["ciphertext"][0] = serde_json::json!((byte + 1) % 256);
    let corrupted_bytes = serde_json::to_vec_pretty(&json).unwrap();
    std::fs::write(&legacy_path, &corrupted_bytes).unwrap();
    let broker = TestBroker::start(home.path());

    let outcome = open_or_migrate_with_owner(
        legacy_dir.path(),
        Box::new(broker.clone()),
        &legacy_keystore,
    )
    .expect("aborts into legacy fallback");

    match &outcome.status {
        MigrationStatus::Failed { code, .. } => assert_eq!(*code, MIGRATION_FAILED),
        other => panic!("expected MigrationStatus::Failed, got {other:?}"),
    }
    assert!(
        !outcome.store.is_unified(),
        "legacy fallback store must stay active"
    );
    assert_eq!(std::fs::read(&legacy_path).unwrap(), corrupted_bytes);
    assert!(migrated_backups(legacy_dir.path()).is_empty());
    assert!(
        broker.store().list(None).is_empty(),
        "nothing may reach the broker"
    );

    assert_eq!(outcome.store.list(None).len(), 49);
    for item in &expected {
        if item.id == corrupted_id {
            assert!(matches!(
                outcome.store.credential(&item.id),
                Err(VaultError::Corrupted(_))
            ));
        } else {
            let cred = outcome.store.credential(&item.id).unwrap();
            assert_eq!(cred.username.as_str(), item.username);
            assert_eq!(cred.password.as_str(), item.password);
        }
    }
}

#[test]
fn denied_presence_keeps_the_legacy_store_and_a_retry_imports_without_duplicates() {
    let legacy_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let legacy_keystore = MemoryKeyStore::default();
    seed_fifty_legacy_logins(legacy_dir.path(), &legacy_keystore);
    // The user declines the first migration's prompt and accepts the next launch's.
    let broker = TestBroker::start_with(
        home.path(),
        vec![Err(PresenceError::Denied), Ok(PresenceMethod::Scripted)],
    );

    let first = open_or_migrate_with_owner(
        legacy_dir.path(),
        Box::new(broker.clone()),
        &legacy_keystore,
    )
    .expect("denial falls back");
    match &first.status {
        MigrationStatus::Failed { code, .. } => assert_eq!(*code, MIGRATION_FAILED),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!first.store.is_unified());
    assert!(legacy_dir.path().join(STORE_FILE).exists());
    assert!(
        broker.store().list(None).is_empty(),
        "a refused import writes nothing"
    );

    // The retry migrates every login exactly once.
    let second = open_or_migrate_with_owner(
        legacy_dir.path(),
        Box::new(broker.clone()),
        &legacy_keystore,
    )
    .expect("retry migrates");
    assert!(matches!(
        second.status,
        MigrationStatus::Migrated {
            migrated_count: 50,
            ..
        }
    ));
    assert_eq!(second.store.list(None).len(), 50);
}

#[test]
fn broker_store_supports_crud_exact_origin_matching_and_needs_no_key_in_this_process() {
    let home = tempfile::tempdir().unwrap();
    let broker = TestBroker::start(home.path());
    let store = broker.store();
    assert!(store.is_unified());
    let origin = canonicalize_origin("https://example.com").unwrap();
    assert_eq!(
        store.classify(&origin, "alice", "pw-1").unwrap(),
        SaveKind::New
    );

    let saved = store.save("https://example.com", "alice", "pw-1").unwrap();
    // Metadata alone cannot tell an unchanged password: classification never reveals.
    assert_eq!(
        store.classify(&origin, "alice", "pw-2").unwrap(),
        SaveKind::Update {
            id: saved.id.clone()
        }
    );
    assert_eq!(store.matches("https://example.com/login?next=/").len(), 1);
    assert!(store.matches("http://example.com/login").is_empty());
    assert!(store.matches("https://sub.example.com/").is_empty());

    let renamed = store.update(&saved.id, "alice2", None).unwrap();
    assert_eq!(renamed.username, "alice2");
    assert_eq!(
        store.credential(&saved.id).unwrap().password.as_str(),
        "pw-1"
    );

    let updated = store.save("https://example.com", "alice2", "pw-2").unwrap();
    assert_eq!(updated.id, saved.id);
    assert!(
        updated.updated_at > saved.updated_at,
        "newer writes sort first"
    );
    assert_eq!(
        store.credential(&saved.id).unwrap().password.as_str(),
        "pw-2"
    );

    assert_eq!(store.list(Some("alice2")).len(), 1);
    store.delete(&saved.id).unwrap();
    assert!(matches!(
        store.credential(&saved.id),
        Err(VaultError::NotFound(_))
    ));
    assert!(store.list(None).is_empty());
}

#[test]
fn broker_store_rejects_unknown_ids_invalid_origins_and_refused_presence() {
    let home = tempfile::tempdir().unwrap();
    let broker = TestBroker::start(home.path());
    let store = broker.store();
    let missing_uuid = uuid::Uuid::new_v4().to_string();
    for unknown_id in [missing_uuid.as_str(), "not-a-valid-uuid"] {
        assert!(matches!(
            store.credential(unknown_id),
            Err(VaultError::NotFound(_))
        ));
        assert!(matches!(
            store.update(unknown_id, "bob", None),
            Err(VaultError::NotFound(_))
        ));
        assert!(matches!(
            store.delete(unknown_id),
            Err(VaultError::NotFound(_))
        ));
    }
    for bad_origin in [
        "ftp://example.com",
        "https://example.com/login",
        "not a url",
        "",
    ] {
        assert!(
            matches!(
                store.save(bad_origin, "alice", "pw-123456"),
                Err(VaultError::InvalidArgument(_))
            ),
            "expected InvalidArgument for origin {bad_origin:?}"
        );
    }
    assert!(matches!(
        store.save("https://example.com", "alice", ""),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(store.list(None).is_empty());

    // A declined broker presence check surfaces as PresenceRefused and writes nothing.
    let other = tempfile::tempdir().unwrap();
    let denying = TestBroker::start_with(other.path(), vec![Err(PresenceError::Denied)]);
    let refused = denying.store();
    assert!(matches!(
        refused.save("https://example.com", "alice", "pw"),
        Err(VaultError::PresenceRefused(_))
    ));
    assert!(refused.list(None).is_empty());
}

#[test]
fn browser_fill_login_succeeds_on_exact_origin_and_rejects_mismatch_and_eval() {
    // Given: a login stored in the unified vault and a signed Purpose::BrowserFill lease
    let home = tempfile::tempdir().unwrap();
    let store = TestBroker::start(home.path()).store();
    // Lease state is the broker's; the test signs leases with its own identity in its own dir.
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();
    let saved = store
        .save("https://example.com", "ada@example.com", "S3NTINEL-fill-pw")
        .unwrap();

    let identity = load_identity(&mem_store, device_id);
    let core_store = Store::open(dir.path(), &identity, &[identity.recipient()]).unwrap();
    let mut lease_state =
        keyferryx_core::lease::open_anchored(dir.path(), &identity, &core_store).unwrap();
    let now_secs = 1_700_000_000i64;
    let machine = "machine-test-1";
    let principal = "ferryx:terminal-agent";
    let lease = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: uuid::Uuid::parse_str(&saved.id).unwrap(),
        principal: principal.to_owned(),
        machine_id: machine.to_owned(),
        purpose: Purpose::BrowserFill {
            origin: "https://example.com".to_owned(),
        },
        issued_at: now_secs,
        expires_at: now_secs + 600,
        max_uses: 1,
        nonce: [42; 16],
    })
    .unwrap();
    let token = keyferryx_core::lease::issue(&identity, &lease, &mut lease_state).unwrap();
    let verified = VerifiedLease::verify(
        &LeaseVerification {
            token: &token,
            now: now_secs,
            expected_machine: machine,
            expected_principal: principal,
        },
        &mut lease_state,
    )
    .expect("lease verifies against anchored lease state");

    let now = Instant::now();
    let mut authority = AuthorityState::default();
    let controller = paired_controller(&mut authority, now);

    // When: filling on the exact origin without an eval grant
    let script = browser_fill_login(
        &store,
        &verified,
        &AgentFillContext {
            page_url: "https://example.com/login?next=/dashboard",
            authority: &authority,
            controller: &controller,
        },
    )
    .expect("exact origin fill succeeds");

    // Then: returns the single autofill.rs/fill.js script
    assert!(script.contains(r#""origin":"https://example.com""#));
    assert!(script.contains("S3NTINEL-fill-pw"));
    assert!(script.contains("window.top === window"));

    // Mismatched origins are rejected with OriginMismatch
    for bad_url in [
        "http://example.com/login",
        "https://example.com:8443/login",
        "https://sub.example.com/login",
        "https://evil.test/login",
        "about:blank",
    ] {
        let err = browser_fill_login(
            &store,
            &verified,
            &AgentFillContext {
                page_url: bad_url,
                authority: &authority,
                controller: &controller,
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, AgentFillError::OriginMismatch { .. }),
            "expected OriginMismatch for {bad_url}, got {err:?}"
        );
    }

    // Eval grant on the same origin blocks browser_fill_login (F6 invariant preserved)
    let eval_approval = authority
        .request_origin_grant(controller, "https://example.com", &[GrantScope::Eval], now)
        .unwrap();
    authority
        .resolve(eval_approval, ApprovalResolution::ApproveOnce, now)
        .unwrap();
    let blocked = browser_fill_login(
        &store,
        &verified,
        &AgentFillContext {
            page_url: "https://example.com/login",
            authority: &authority,
            controller: &controller,
        },
    )
    .unwrap_err();
    assert!(matches!(blocked, AgentFillError::EvalBlocksVault));

    // Wrong purpose lease is rejected with WrongPurpose (even with a validly signed token)
    let wrong_purpose_lease = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: uuid::Uuid::parse_str(&saved.id).unwrap(),
        principal: principal.to_owned(),
        machine_id: machine.to_owned(),
        purpose: Purpose::SshAskpass {
            host: "example.com".to_owned(),
        },
        issued_at: now_secs,
        expires_at: now_secs + 600,
        max_uses: 1,
        nonce: [7; 16],
    })
    .unwrap();
    let wrong_purpose_token =
        keyferryx_core::lease::issue(&identity, &wrong_purpose_lease, &mut lease_state).unwrap();
    let wrong_purpose = VerifiedLease::verify(
        &LeaseVerification {
            token: &wrong_purpose_token,
            now: now_secs,
            expected_machine: machine,
            expected_principal: principal,
        },
        &mut lease_state,
    )
    .expect("signed SshAskpass token verifies at lease layer");
    let wrong_err = browser_fill_login(
        &store,
        &wrong_purpose,
        &AgentFillContext {
            page_url: "https://example.com/login",
            authority: &authority,
            controller: &controller,
        },
    )
    .unwrap_err();
    assert!(matches!(wrong_err, AgentFillError::WrongPurpose));
}

#[test]
fn verified_lease_binds_strictly_to_signed_token_payload_and_blocks_substitution() {
    // Given: two logins in the unified vault for distinct origins A and B
    let home = tempfile::tempdir().unwrap();
    let store = TestBroker::start(home.path()).store();
    // Lease state is the broker's; the test signs leases with its own identity in its own dir.
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();
    let item_a = store
        .save(
            "https://alpha.example.com",
            "alice@alpha.test",
            "ALPHA-SECRET-PW",
        )
        .unwrap();
    let item_b = store
        .save(
            "https://beta.example.com",
            "bob@beta.test",
            "BETA-SECRET-PW",
        )
        .unwrap();

    let identity = load_identity(&mem_store, device_id);
    let core_store = Store::open(dir.path(), &identity, &[identity.recipient()]).unwrap();
    let mut lease_state =
        keyferryx_core::lease::open_anchored(dir.path(), &identity, &core_store).unwrap();
    let now_secs = 1_700_000_000i64;
    let machine = "machine-d1-test";
    let principal = "ferryx:terminal-agent";
    let item_a_uuid = uuid::Uuid::parse_str(&item_a.id).unwrap();
    let item_b_uuid = uuid::Uuid::parse_str(&item_b.id).unwrap();

    let lease_a = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: item_a_uuid,
        principal: principal.to_owned(),
        machine_id: machine.to_owned(),
        purpose: Purpose::BrowserFill {
            origin: "https://alpha.example.com".to_owned(),
        },
        issued_at: now_secs,
        expires_at: now_secs + 600,
        max_uses: 1,
        nonce: [11; 16],
    })
    .unwrap();
    let token_a = keyferryx_core::lease::issue(&identity, &lease_a, &mut lease_state).unwrap();

    // When: verifying token A via VerifiedLease::verify (no caller-supplied Lease)
    let verified_a = VerifiedLease::verify(
        &LeaseVerification {
            token: &token_a,
            now: now_secs,
            expected_machine: machine,
            expected_principal: principal,
        },
        &mut lease_state,
    )
    .expect("token A verifies");

    // Then: derived lease is bound strictly to item A / origin A
    assert_eq!(verified_a.lease().item_id, item_a_uuid);
    assert_eq!(
        verified_a.lease().purpose,
        Purpose::BrowserFill {
            origin: "https://alpha.example.com".to_owned(),
        }
    );

    let now = Instant::now();
    let mut authority = AuthorityState::default();
    let controller = paired_controller(&mut authority, now);

    // Passing token A's VerifiedLease to origin B fails with OriginMismatch
    let cross_origin_err = browser_fill_login(
        &store,
        &verified_a,
        &AgentFillContext {
            page_url: "https://beta.example.com/login",
            authority: &authority,
            controller: &controller,
        },
    )
    .unwrap_err();
    assert!(matches!(
        cross_origin_err,
        AgentFillError::OriginMismatch { .. }
    ));

    // Replaying the single-use token A fails with MaxUsesExceeded
    let replay_err = VerifiedLease::verify(
        &LeaseVerification {
            token: &token_a,
            now: now_secs,
            expected_machine: machine,
            expected_principal: principal,
        },
        &mut lease_state,
    )
    .unwrap_err();
    assert!(matches!(
        replay_err,
        AgentFillError::Lease(LeaseError::MaxUsesExceeded)
    ));

    // Swapping payload to item B / origin B while keeping token A's signature fails BadSignature
    let forged_b = Lease::new(LeaseInput {
        lease_id: lease_a.lease_id,
        item_id: item_b_uuid,
        principal: principal.to_owned(),
        machine_id: machine.to_owned(),
        purpose: Purpose::BrowserFill {
            origin: "https://beta.example.com".to_owned(),
        },
        issued_at: now_secs,
        expires_at: now_secs + 600,
        max_uses: 1,
        nonce: lease_a.nonce,
    })
    .unwrap();
    let (_, sig_a) = token_a.split_once('.').unwrap();
    let forged_payload = URL_SAFE_NO_PAD.encode(postcard::to_allocvec(&forged_b).unwrap());
    let forged_token = format!("{forged_payload}.{sig_a}");
    let forged_err = VerifiedLease::verify(
        &LeaseVerification {
            token: &forged_token,
            now: now_secs,
            expected_machine: machine,
            expected_principal: principal,
        },
        &mut lease_state,
    )
    .unwrap_err();
    assert!(matches!(
        forged_err,
        AgentFillError::Lease(LeaseError::BadSignature)
    ));

    // Cross-bound token (item A bound to origin B) fails OriginMismatch against item A's origin
    let mismatched_item_lease = Lease::new(LeaseInput {
        lease_id: uuid::Uuid::new_v4(),
        item_id: item_a_uuid,
        principal: principal.to_owned(),
        machine_id: machine.to_owned(),
        purpose: Purpose::BrowserFill {
            origin: "https://beta.example.com".to_owned(),
        },
        issued_at: now_secs,
        expires_at: now_secs + 600,
        max_uses: 1,
        nonce: [12; 16],
    })
    .unwrap();
    let mismatched_token =
        keyferryx_core::lease::issue(&identity, &mismatched_item_lease, &mut lease_state).unwrap();
    let verified_mismatched = VerifiedLease::verify(
        &LeaseVerification {
            token: &mismatched_token,
            now: now_secs,
            expected_machine: machine,
            expected_principal: principal,
        },
        &mut lease_state,
    )
    .expect("cross-bound token verifies signature before fill checks");
    let item_origin_err = browser_fill_login(
        &store,
        &verified_mismatched,
        &AgentFillContext {
            page_url: "https://beta.example.com/login",
            authority: &authority,
            controller: &controller,
        },
    )
    .unwrap_err();
    assert!(matches!(
        item_origin_err,
        AgentFillError::OriginMismatch { .. }
    ));
}

#[test]
fn concurrent_open_or_migrate_serializes_without_spurious_failure() {
    const CALLERS: usize = 4;

    for _round in 0..5 {
        let legacy_dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let legacy_keystore = MemoryKeyStore::default();
        let expected = seed_fifty_legacy_logins(legacy_dir.path(), &legacy_keystore);
        let legacy_path = legacy_dir.path().join(STORE_FILE);
        let original_bytes = std::fs::read(&legacy_path).unwrap();
        let broker = TestBroker::start_with(home.path(), vec![Ok(PresenceMethod::Scripted); 1]);
        let barrier = std::sync::Barrier::new(CALLERS);

        let outcomes = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..CALLERS)
                .map(|_| {
                    scope.spawn(|| {
                        let owner = Box::new(broker.clone());
                        barrier.wait();
                        open_or_migrate_with_owner(legacy_dir.path(), owner, &legacy_keystore)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("worker thread completes"))
                .collect::<Vec<_>>()
        });

        let mut migrated = 0usize;
        let mut already_migrated = 0usize;
        for result in outcomes {
            let outcome = result.expect("concurrent open_or_migrate must not error");
            assert!(
                outcome.store.is_unified(),
                "every concurrent caller must receive the unified broker store"
            );
            assert_eq!(outcome.store.list(None).len(), expected.len());
            match outcome.status {
                MigrationStatus::Migrated {
                    migrated_count,
                    backup_path,
                } => {
                    assert_eq!(migrated_count, expected.len());
                    assert_eq!(std::fs::read(&backup_path).unwrap(), original_bytes);
                    migrated += 1;
                }
                MigrationStatus::NoLegacyStore => already_migrated += 1,
                other => panic!("unexpected concurrent migration status: {other:?}"),
            }
        }

        assert_eq!(migrated, 1, "exactly one caller should perform migration");
        assert_eq!(
            already_migrated,
            CALLERS - 1,
            "all other callers should observe the completed migration cleanly"
        );
        assert!(
            !legacy_path.exists(),
            "vault.json must be renamed after migration"
        );
        let backups = migrated_backups(legacy_dir.path());
        assert_eq!(backups.len(), 1, "exactly one backup file must be created");
        assert_eq!(std::fs::read(&backups[0]).unwrap(), original_bytes);
        assert_eq!(
            legacy_keystore.slots.lock().len(),
            1,
            "legacy keystore key must never be deleted"
        );
    }
}
