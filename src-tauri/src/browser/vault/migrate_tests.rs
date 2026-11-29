use std::path::Path;
use std::time::Instant;

use keyferryx_core::identity::{load_for_broker, DeviceId, Identity, MemoryStore};
use keyferryx_core::lease::{Lease, LeaseInput, Purpose};
use keyferryx_core::store::{ItemId, ItemKind, Store};

use crate::browser::agent::authority::AuthorityState;
use crate::browser::agent::{ApprovalResolution, ControllerId, GrantScope};

use super::agent_fill::{
    browser_fill_login, AgentFillContext, AgentFillError, LeaseVerification, VerifiedLease,
};
use super::keystore::MemoryKeyStore;
use super::migrate::{
    open_or_migrate_with_identity, MigrationPaths, MigrationStatus, MIGRATION_FAILED,
};
use super::origin::canonicalize_origin;
use super::store::{SaveKind, VaultError, VaultStore, STORE_FILE};
use super::unified_meta::{is_browser_migrated, read_meta, BROWSER_MIGRATED_META_KEY};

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
    let mut legacy = VaultStore::open(dir, keystore).expect("legacy store opens");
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

#[test]
fn fifty_item_legacy_vault_migrates_with_exact_equality_and_readonly_backup() {
    // Given: a 50-item legacy AES-256-GCM vault.json and an empty unified vault home
    let legacy_dir = tempfile::tempdir().unwrap();
    let unified_dir = tempfile::tempdir().unwrap();
    let legacy_keystore = MemoryKeyStore::default();
    let (mem_store, device_id) = test_identity();

    let expected = seed_fifty_legacy_logins(legacy_dir.path(), &legacy_keystore);
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let original_bytes = std::fs::read(&legacy_path).unwrap();
    assert_eq!(legacy_keystore.slots.lock().len(), 1);

    // When: first-open migration runs
    let paths = MigrationPaths {
        unified_home: unified_dir.path(),
        legacy_dir: legacy_dir.path(),
    };
    let outcome = open_or_migrate_with_identity(
        paths,
        load_identity(&mem_store, device_id),
        &legacy_keystore,
    )
    .expect("migration succeeds");

    // Then: all 50 items migrated with exact equality, meta marked, backup renamed (0400), key preserved
    let backup_path = match outcome.status {
        MigrationStatus::Migrated { migrated_count, backup_path } => {
            assert_eq!(migrated_count, 50);
            backup_path
        }
        other => panic!("expected Migrated, got {other:?}"),
    };
    assert!(outcome.store.is_unified());
    assert_eq!(outcome.store.list(None).len(), 50);
    assert!(is_browser_migrated(unified_dir.path()).unwrap());
    assert_eq!(
        read_meta(unified_dir.path(), BROWSER_MIGRATED_META_KEY).unwrap().as_deref(),
        Some(b"1".as_slice())
    );

    assert!(!legacy_path.exists(), "vault.json must be renamed after verification");
    let backup_name = backup_path.file_name().unwrap().to_str().unwrap();
    assert!(backup_name.starts_with("vault.json.migrated-"));
    assert_eq!(std::fs::read(&backup_path).unwrap(), original_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o400, "renamed backup must be mode 0400 on unix");
    }
    assert_eq!(
        legacy_keystore.slots.lock().len(),
        1,
        "legacy keystore key must never be deleted"
    );

    // Verify exact (id, origin, username, password) through both VaultStore and keyferryx_core::store::Store
    let verify_id = load_identity(&mem_store, device_id);
    let core_store =
        Store::open(unified_dir.path(), &verify_id, &[verify_id.recipient()]).unwrap();
    assert_eq!(core_store.list().unwrap().len(), 50);

    for item in &expected {
        let cred = outcome.store.credential(&item.id).unwrap();
        assert_eq!(cred.origin.as_str(), item.origin);
        assert_eq!(cred.username.as_str(), item.username);
        assert_eq!(cred.password.as_str(), item.password);

        let core_item = core_store
            .get(&ItemId::try_from(item.id.clone()).unwrap())
            .unwrap()
            .item;
        assert_eq!(core_item.kind, ItemKind::Login);
        assert_eq!(core_item.origin.as_deref(), Some(item.origin.as_str()));
        assert_eq!(
            core_item.username.as_ref().map(|u| u.expose_secret()),
            Some(item.username.as_str())
        );
        assert_eq!(core_item.secret.expose_secret(), item.password);
    }

    // Reopening after migration reports AlreadyMigrated and keeps the backup untouched
    let second = open_or_migrate_with_identity(
        paths,
        load_identity(&mem_store, device_id),
        &legacy_keystore,
    )
    .expect("reopen succeeds");
    assert_eq!(second.status, MigrationStatus::AlreadyMigrated);
    assert!(second.store.is_unified());
    assert_eq!(second.store.list(None).len(), 50);
}

#[test]
fn corrupted_record_in_fifty_item_legacy_vault_aborts_and_keeps_legacy_fallback() {
    // Given: a 50-item legacy vault.json with 1 corrupted ciphertext byte
    let legacy_dir = tempfile::tempdir().unwrap();
    let unified_dir = tempfile::tempdir().unwrap();
    let legacy_keystore = MemoryKeyStore::default();
    let (mem_store, device_id) = test_identity();

    let expected = seed_fifty_legacy_logins(legacy_dir.path(), &legacy_keystore);
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&legacy_path).unwrap()).unwrap();
    let corrupted_index = 24usize;
    let corrupted_id = json["items"][corrupted_index]["id"].as_str().unwrap().to_owned();
    let byte = json["items"][corrupted_index]["record"]["ciphertext"][0]
        .as_u64()
        .unwrap();
    json["items"][corrupted_index]["record"]["ciphertext"][0] = serde_json::json!((byte + 1) % 256);
    let corrupted_bytes = serde_json::to_vec_pretty(&json).unwrap();
    std::fs::write(&legacy_path, &corrupted_bytes).unwrap();

    // When: migration runs on the partially corrupted legacy vault
    let paths = MigrationPaths {
        unified_home: unified_dir.path(),
        legacy_dir: legacy_dir.path(),
    };
    let outcome = open_or_migrate_with_identity(
        paths,
        load_identity(&mem_store, device_id),
        &legacy_keystore,
    )
    .expect("aborts into legacy fallback");

    // Then: MIGRATION_FAILED reported, vault.json untouched, no backup renamed, unified empty, fallback works
    match &outcome.status {
        MigrationStatus::Failed { code, .. } => assert_eq!(*code, MIGRATION_FAILED),
        other => panic!("expected MigrationStatus::Failed, got {other:?}"),
    }
    assert!(!outcome.store.is_unified(), "legacy fallback store must stay active");
    assert_eq!(
        std::fs::read(&legacy_path).unwrap(),
        corrupted_bytes,
        "vault.json must remain byte-for-byte untouched"
    );
    let migrated_backups: Vec<_> = std::fs::read_dir(legacy_dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("vault.json.migrated-"))
        .collect();
    assert!(migrated_backups.is_empty(), "vault.json must not be renamed on failure");
    assert!(!is_browser_migrated(unified_dir.path()).unwrap());

    let check_id = load_identity(&mem_store, device_id);
    let core_store =
        Store::open(unified_dir.path(), &check_id, &[check_id.recipient()]).unwrap();
    assert!(core_store.list().unwrap().is_empty(), "nothing may be written to unified store");

    // All 49 intact legacy items remain readable via the fallback store
    assert_eq!(outcome.store.list(None).len(), 49);
    for item in &expected {
        if item.id == corrupted_id {
            assert!(matches!(outcome.store.credential(&item.id), Err(VaultError::Corrupted(_))));
        } else {
            let cred = outcome.store.credential(&item.id).unwrap();
            assert_eq!(cred.origin.as_str(), item.origin);
            assert_eq!(cred.username.as_str(), item.username);
            assert_eq!(cred.password.as_str(), item.password);
        }
    }
}

#[test]
fn unified_vault_store_supports_full_crud_and_exact_origin_matching() {
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();

    let mut store =
        VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id)).unwrap();
    assert!(store.is_unified());
    let origin = canonicalize_origin("https://example.com").unwrap();
    assert_eq!(store.classify(&origin, "alice", "pw-1").unwrap(), SaveKind::New);

    let saved = store.save("https://example.com", "alice", "pw-1").unwrap();
    assert_eq!(store.classify(&origin, "alice", "pw-1").unwrap(), SaveKind::Unchanged);
    assert_eq!(
        store.classify(&origin, "alice", "pw-2").unwrap(),
        SaveKind::Update { id: saved.id.clone() }
    );
    assert_eq!(store.matches("https://example.com/login?next=/").len(), 1);
    assert!(store.matches("http://example.com/login").is_empty());
    assert!(store.matches("https://sub.example.com/").is_empty());

    let renamed = store.update(&saved.id, "alice2", None).unwrap();
    assert_eq!(renamed.username, "alice2");
    assert_eq!(store.credential(&saved.id).unwrap().password.as_str(), "pw-1");

    let updated = store.save("https://example.com", "alice2", "pw-2").unwrap();
    assert_eq!(updated.id, saved.id);
    assert_eq!(store.credential(&saved.id).unwrap().password.as_str(), "pw-2");

    drop(store);
    let mut reopened =
        VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id)).unwrap();
    assert_eq!(reopened.list(Some("alice2")).len(), 1);
    reopened.delete(&saved.id).unwrap();
    assert!(matches!(reopened.credential(&saved.id), Err(VaultError::NotFound(_))));
}

#[test]
fn browser_fill_login_succeeds_on_exact_origin_and_rejects_mismatch_and_eval() {
    // Given: a login stored in the unified vault and a signed Purpose::BrowserFill lease
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();
    let mut store =
        VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id)).unwrap();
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
        lease,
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

    // Wrong purpose lease is rejected with WrongPurpose
    let wrong_purpose = VerifiedLease::from_verified(
        Lease::new(LeaseInput {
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
        .unwrap(),
    );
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
