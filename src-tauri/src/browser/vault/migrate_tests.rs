use std::path::Path;
use std::time::Instant;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use keyferryx_core::identity::{
    load_for_broker, DeviceId, Identity, IdentityError, IdentityStore, MemoryStore, Secret,
};
use keyferryx_core::lease::{Lease, LeaseError, LeaseInput, Purpose};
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
use super::unified_meta::{
    is_browser_migrated, load_identity_from, read_meta, write_meta, BROWSER_MIGRATED_META_KEY,
    BROWSER_MIGRATED_META_VALUE,
};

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
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();
    let mut store =
        VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id)).unwrap();
    let item_a = store
        .save("https://alpha.example.com", "alice@alpha.test", "ALPHA-SECRET-PW")
        .unwrap();
    let item_b = store
        .save("https://beta.example.com", "bob@beta.test", "BETA-SECRET-PW")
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
    assert!(matches!(cross_origin_err, AgentFillError::OriginMismatch { .. }));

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
    assert!(matches!(replay_err, AgentFillError::Lease(LeaseError::MaxUsesExceeded)));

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
    assert!(matches!(forged_err, AgentFillError::Lease(LeaseError::BadSignature)));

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
    assert!(matches!(item_origin_err, AgentFillError::OriginMismatch { .. }));
}

#[test]
fn unified_store_reports_corrupted_when_sqlite_ciphertext_blob_is_tampered() {
    // Given: a login persisted in the unified SQLite vault.db
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();
    let mut store =
        VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id)).unwrap();
    let saved = store
        .save("https://bank.example.com", "ada@bank.example.com", "S3cr3t-Bank-Pw")
        .unwrap();

    // When: a byte in the encrypted SQLite blob is tampered with on disk
    let conn = rusqlite::Connection::open(dir.path().join("vault.db")).unwrap();
    let mut blob: Vec<u8> = conn
        .query_row("SELECT blob FROM items WHERE id = ?1", [&saved.id], |row| row.get(0))
        .unwrap();
    assert!(!blob.is_empty());
    let mid = blob.len() / 2;
    blob[mid] ^= 0xFF;
    conn.execute("UPDATE items SET blob = ?1 WHERE id = ?2", rusqlite::params![blob, &saved.id])
        .unwrap();
    drop(conn);

    // Then: both credential read and fresh store open fail closed with VaultError::Corrupted
    assert!(matches!(store.credential(&saved.id), Err(VaultError::Corrupted(_))));
    let reopened = VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id));
    assert!(matches!(reopened, Err(VaultError::Corrupted(_))));
}

#[test]
fn unified_store_rejects_unknown_ids_and_invalid_origins() {
    // Given: an empty unified vault store
    let dir = tempfile::tempdir().unwrap();
    let (mem_store, device_id) = test_identity();
    let mut store =
        VaultStore::open_unified(dir.path(), load_identity(&mem_store, device_id)).unwrap();

    // When / Then: unknown valid UUID and malformed ids return VaultError::NotFound
    let missing_uuid = uuid::Uuid::new_v4().to_string();
    for unknown_id in [missing_uuid.as_str(), "not-a-valid-uuid"] {
        assert!(matches!(store.credential(unknown_id), Err(VaultError::NotFound(_))));
        assert!(matches!(store.update(unknown_id, "bob", None), Err(VaultError::NotFound(_))));
        assert!(matches!(store.delete(unknown_id), Err(VaultError::NotFound(_))));
    }

    // When / Then: invalid origins and empty passwords return VaultError::InvalidArgument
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
}

struct UnavailableIdentityStore;

impl IdentityStore for UnavailableIdentityStore {
    fn load(&self, _device: DeviceId) -> Result<Option<Secret>, IdentityError> {
        Err(IdentityError::FileFallbackDisabled)
    }

    fn store(&self, _device: DeviceId, _secret: &Secret) -> Result<(), IdentityError> {
        Err(IdentityError::FileFallbackDisabled)
    }

    fn delete(&self, _device: DeviceId) -> Result<(), IdentityError> {
        Err(IdentityError::FileFallbackDisabled)
    }
}

#[test]
fn unified_store_reports_unavailable_or_corrupted_on_missing_or_unreadable_identity() {
    // Given: an identity store whose file fallback / OS keystore is disabled
    let unavailable_dir = tempfile::tempdir().unwrap();
    let unavailable_err =
        load_identity_from(unavailable_dir.path(), &UnavailableIdentityStore).unwrap_err();
    assert!(matches!(unavailable_err, VaultError::Unavailable(_)));

    // Given: an existing unified vault sealed under identity A, opened with missing/different identity B
    let sealed_dir = tempfile::tempdir().unwrap();
    let (mem_a, dev_a) = test_identity();
    let mut store_a =
        VaultStore::open_unified(sealed_dir.path(), load_identity(&mem_a, dev_a)).unwrap();
    store_a
        .save("https://vault.example.com", "alice", "Secret-For-A")
        .unwrap();
    drop(store_a);

    let (mem_b, dev_b) = test_identity();
    let wrong_id_err = VaultStore::open_unified(sealed_dir.path(), load_identity(&mem_b, dev_b));
    assert!(matches!(wrong_id_err, Err(VaultError::Corrupted(_))));

    // Given: an identity.age file with insecure permissions or corrupted secret under default open
    let corrupt_id_dir = tempfile::tempdir().unwrap();
    let identity_path = corrupt_id_dir.path().join("identity.age");
    std::fs::write(&identity_path, b"not-a-valid-age-identity").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&identity_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let insecure_open = VaultStore::open_unified_default(corrupt_id_dir.path());
    assert!(
        matches!(
            insecure_open,
            Err(VaultError::Corrupted(_) | VaultError::Unavailable(_) | VaultError::Keystore(_))
        ),
        "insecure or unavailable identity must fail closed"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&identity_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let corrupt_secret_open = VaultStore::open_unified_default(corrupt_id_dir.path());
    assert!(
        matches!(
            corrupt_secret_open,
            Err(VaultError::Corrupted(_) | VaultError::Unavailable(_) | VaultError::Keystore(_))
        ),
        "corrupted identity secret must fail closed"
    );

    // Given: an unreadable home path (regular file instead of directory)
    let file_parent = tempfile::tempdir().unwrap();
    let file_home = file_parent.path().join("not-a-dir");
    std::fs::write(&file_home, b"file").unwrap();
    assert!(matches!(
        VaultStore::open_unified_default(&file_home),
        Err(VaultError::Io(_))
    ));
}

#[test]
fn already_migrated_open_recovers_orphaned_legacy_vault_json_idempotently() {
    // Given: legacy vault.json still exists while unified meta["browser_migrated"] == "1"
    // (simulating a crash between write_meta and rename_legacy_to_backup)
    let legacy_dir = tempfile::tempdir().unwrap();
    let unified_dir = tempfile::tempdir().unwrap();
    let legacy_keystore = MemoryKeyStore::default();
    let (mem_store, device_id) = test_identity();

    let mut legacy = VaultStore::open(legacy_dir.path(), &legacy_keystore).unwrap();
    legacy
        .save("https://recover.example.com", "ada", "Recover-Secret-1")
        .unwrap();
    drop(legacy);
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let original_bytes = std::fs::read(&legacy_path).unwrap();

    let mut unified =
        VaultStore::open_unified(unified_dir.path(), load_identity(&mem_store, device_id)).unwrap();
    unified
        .save("https://recover.example.com", "ada", "Recover-Secret-1")
        .unwrap();
    drop(unified);
    write_meta(
        unified_dir.path(),
        BROWSER_MIGRATED_META_KEY,
        BROWSER_MIGRATED_META_VALUE,
    )
    .unwrap();
    assert!(legacy_path.exists());

    // When: opening the vault again
    let paths = MigrationPaths {
        unified_home: unified_dir.path(),
        legacy_dir: legacy_dir.path(),
    };
    let recovered = open_or_migrate_with_identity(
        paths,
        load_identity(&mem_store, device_id),
        &legacy_keystore,
    )
    .expect("crash recovery open succeeds");

    // Then: AlreadyMigrated returned, orphaned vault.json renamed to vault.json.migrated-* (0400)
    assert_eq!(recovered.status, MigrationStatus::AlreadyMigrated);
    assert!(recovered.store.is_unified());
    assert_eq!(recovered.store.list(None).len(), 1);
    assert!(!legacy_path.exists(), "orphaned vault.json must be renamed on open");

    let backups: Vec<_> = std::fs::read_dir(legacy_dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("vault.json.migrated-"))
        .collect();
    assert_eq!(backups.len(), 1, "exactly one read-only backup must be created");
    let backup_path = backups[0].path();
    assert_eq!(std::fs::read(&backup_path).unwrap(), original_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o400, "recovered backup must be mode 0400 on unix");
    }

    // Reopening a second time is idempotent and leaves the backup untouched
    let second = open_or_migrate_with_identity(
        paths,
        load_identity(&mem_store, device_id),
        &legacy_keystore,
    )
    .expect("subsequent open stays idempotent");
    assert_eq!(second.status, MigrationStatus::AlreadyMigrated);
    let backups_after: Vec<_> = std::fs::read_dir(legacy_dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("vault.json.migrated-"))
        .collect();
    assert_eq!(backups_after.len(), 1);
}
