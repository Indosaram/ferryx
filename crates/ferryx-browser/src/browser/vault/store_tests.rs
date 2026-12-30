use super::*;
use crate::browser::vault::keystore::MemoryKeyStore;

fn open(dir: &Path, keystore: &MemoryKeyStore) -> VaultStore {
    VaultStore::open(dir, keystore).expect("vault opens")
}

fn read_file(dir: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(dir.join(STORE_FILE)).unwrap()).unwrap()
}

#[test]
fn a_saved_login_survives_reopening_and_is_encrypted_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let saved = open(dir.path(), &keystore)
        .save("https://example.com", "alice@example.com", "S3NTINEL-pw")
        .unwrap();

    let raw = std::fs::read_to_string(dir.path().join(STORE_FILE)).unwrap();
    assert!(!raw.contains("S3NTINEL-pw"));
    assert!(!raw.contains("alice@example.com"));
    assert_eq!(keystore.slots.lock().len(), 1);

    let reopened = open(dir.path(), &keystore);
    assert_eq!(reopened.list(None), vec![saved.clone()]);
    let credential = reopened.credential(&saved.id).unwrap();
    assert_eq!(credential.username.as_str(), "alice@example.com");
    assert_eq!(credential.password.as_str(), "S3NTINEL-pw");
}

#[test]
fn the_same_username_updates_and_a_new_username_adds() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let origin = canonicalize_origin("https://example.com").unwrap();
    assert_eq!(store.classify(&origin, "a", "1").unwrap(), SaveKind::New);
    let first = store.save("https://example.com", "a", "pw-1").unwrap();
    assert_eq!(
        store.classify(&origin, "a", "pw-1").unwrap(),
        SaveKind::Unchanged
    );
    assert_eq!(
        store.classify(&origin, "a", "pw-2").unwrap(),
        SaveKind::Update {
            id: first.id.clone()
        }
    );
    let updated = store.save("https://example.com", "a", "pw-2").unwrap();
    assert_eq!(updated.id, first.id);
    assert_eq!(
        store.credential(&first.id).unwrap().password.as_str(),
        "pw-2"
    );
    store.save("https://example.com", "b", "pw-3").unwrap();
    assert_eq!(store.list(None).len(), 2);
}

#[test]
fn matches_are_exact_origin_only() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let saved = store.save("https://example.com", "a", "pw").unwrap();
    assert_eq!(store.matches("https://example.com/login?x=1"), vec![saved]);
    for page in [
        "http://example.com/login",
        "https://example.com:8443/",
        "https://sub.example.com/",
        "https://example.com.evil.test/",
        "about:blank",
    ] {
        assert!(store.matches(page).is_empty(), "{page} must not match");
    }
}

#[test]
fn list_searches_origin_and_username_and_delete_persists() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let a = store.save("https://mail.test", "alice", "pw").unwrap();
    store.save("https://bank.test", "bob", "pw").unwrap();
    assert_eq!(store.list(Some("MAIL")).len(), 1);
    assert_eq!(store.list(Some("bob")).len(), 1);
    assert_eq!(store.list(Some("  ")).len(), 2);
    store.delete(&a.id).unwrap();
    assert!(matches!(store.delete(&a.id), Err(VaultError::NotFound(_))));
    assert_eq!(open(dir.path(), &keystore).list(None).len(), 1);
}

#[test]
fn update_keeps_the_password_when_none_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let saved = store.save("https://example.com", "a", "pw").unwrap();
    let renamed = store.update(&saved.id, "b", None).unwrap();
    assert_eq!(renamed.username, "b");
    assert_eq!(store.credential(&saved.id).unwrap().password.as_str(), "pw");
    assert!(matches!(
        store.update(&saved.id, "b", Some("")),
        Err(VaultError::InvalidArgument(_))
    ));
}

#[test]
fn a_wrong_key_in_the_keystore_reports_corruption_and_keeps_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    open(dir.path(), &keystore)
        .save("https://example.com", "a", "pw")
        .unwrap();
    let before = std::fs::read(dir.path().join(STORE_FILE)).unwrap();
    for slot in keystore.slots.lock().values_mut() {
        *slot = vec![9; 32];
    }
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Corrupted(_))
    ));
    assert_eq!(std::fs::read(dir.path().join(STORE_FILE)).unwrap(), before);
}

#[test]
fn a_missing_or_malformed_key_reports_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    open(dir.path(), &keystore)
        .save("https://example.com", "a", "pw")
        .unwrap();
    for slot in keystore.slots.lock().values_mut() {
        *slot = vec![1; 7];
    }
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Corrupted(_))
    ));
    keystore.slots.lock().clear();
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Corrupted(_))
    ));
}

#[test]
fn a_corrupted_store_file_is_reported_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    std::fs::write(dir.path().join(STORE_FILE), b"{not json").unwrap();
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Corrupted(_))
    ));
    assert_eq!(
        std::fs::read(dir.path().join(STORE_FILE)).unwrap(),
        b"{not json"
    );
}

#[test]
fn a_flipped_ciphertext_byte_or_a_moved_record_fails_authentication() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    {
        let store = open(dir.path(), &keystore);
        store.save("https://example.com", "a", "pw").unwrap();
        store.save("https://other.test", "b", "pw2").unwrap();
    }
    let pristine = read_file(dir.path());

    let mut flipped = pristine.clone();
    let byte = flipped["items"][0]["record"]["ciphertext"][0]
        .as_u64()
        .unwrap();
    flipped["items"][0]["record"]["ciphertext"][0] = serde_json::json!((byte + 1) % 256);
    std::fs::write(
        dir.path().join(STORE_FILE),
        serde_json::to_vec(&flipped).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Corrupted(_))
    ));

    // A record moved to another origin (an attacker editing the file to get a fill elsewhere).
    let mut moved = pristine;
    moved["items"][0]["origin"] = serde_json::json!("https://evil.test");
    std::fs::write(
        dir.path().join(STORE_FILE),
        serde_json::to_vec(&moved).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Corrupted(_))
    ));
}

#[test]
fn no_keystore_means_unavailable_and_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore {
        unavailable: Some("no secret service".into()),
        ..Default::default()
    };
    assert!(matches!(
        VaultStore::open(dir.path(), &keystore),
        Err(VaultError::Unavailable(_))
    ));
    assert!(!dir.path().join(STORE_FILE).exists());
}

#[test]
fn bad_inputs_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    assert!(matches!(
        store.save("https://example.com/login", "a", "pw"),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.save("file:///x", "a", "pw"),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.save("https://example.com", "a", ""),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.credential("nope"),
        Err(VaultError::NotFound(_))
    ));
}

#[test]
fn write_durably_replaces_the_file_and_leaves_no_staging_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.json");
    let staging = dir.path().join("data.json.tmp");
    std::fs::write(&path, b"old contents").unwrap();

    write_durably(&path, &staging, b"new").unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert!(!staging.exists());
}

struct CountingMockOwner {
    items: parking_lot::Mutex<Vec<serde_json::Value>>,
    list_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    import_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingMockOwner {
    fn new(
        items: Vec<serde_json::Value>,
        list_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        import_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            items: parking_lot::Mutex::new(items),
            list_calls,
            import_calls,
        }
    }
}

impl OwnerTransport for CountingMockOwner {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, VaultError> {
        use std::sync::atomic::Ordering;
        match method {
            "items.list" => {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                let items = self.items.lock().clone();
                Ok(serde_json::Value::Array(items))
            }
            "import" => {
                self.import_calls.fetch_add(1, Ordering::SeqCst);
                let encoded = params["data"].as_str().unwrap_or_default();
                use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
                let decoded = BASE64.decode(encoded).unwrap_or_default();
                let payload: serde_json::Value =
                    serde_json::from_slice(&decoded).unwrap_or_default();
                let imported = payload["items"].as_array().map_or(0, Vec::len);
                Ok(serde_json::json!({
                    "imported": imported,
                    "skipped_duplicates": 0
                }))
            }
            other => Err(VaultError::Unavailable(format!(
                "unexpected method {other}"
            ))),
        }
    }
}

#[test]
fn classify_many_and_save_new_batch_handle_duplicates_conflicts_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let existing = store
        .save("https://a.example", "alice", "pw-existing")
        .unwrap();
    let origin_a = canonicalize_origin("https://a.example").unwrap();
    let origin_b = canonicalize_origin("https://b.example").unwrap();

    assert!(store.classify_many(&[]).unwrap().is_empty());

    let candidates = vec![
        NewLogin {
            origin: &origin_a,
            username: "alice",
            password: "pw-existing",
        },
        NewLogin {
            origin: &origin_a,
            username: "alice",
            password: "pw-different",
        },
        NewLogin {
            origin: &origin_b,
            username: "bob",
            password: "pw-bob",
        },
    ];
    let kinds = store.classify_many(&candidates).unwrap();
    assert_eq!(
        kinds,
        vec![
            SaveKind::Unchanged,
            SaveKind::Update {
                id: existing.id.clone()
            },
            SaveKind::New,
        ]
    );

    // Batch save with an already-existing login, a new login, and an intra-batch duplicate.
    let batch = vec![
        NewLogin {
            origin: &origin_a,
            username: "alice",
            password: "pw-existing",
        },
        NewLogin {
            origin: &origin_b,
            username: "bob",
            password: "pw-bob",
        },
        NewLogin {
            origin: &origin_b,
            username: "bob",
            password: "pw-bob-dup",
        },
    ];
    let counts = store.save_new_logins(&batch).unwrap();
    assert_eq!(counts.imported, 1);
    assert_eq!(counts.skipped_duplicates, 2);

    let reopened = open(dir.path(), &keystore);
    assert_eq!(reopened.list(None).len(), 2);
    let bob = reopened
        .list(None)
        .into_iter()
        .find(|item| item.username == "bob")
        .expect("bob persisted");
    assert_eq!(
        reopened.credential(&bob.id).unwrap().password.as_str(),
        "pw-bob"
    );
}

#[test]
fn save_new_batch_rolls_back_on_validation_error_and_readonly_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let origin = canonicalize_origin("https://rollback.example").unwrap();

    // Bad condition: invalid empty password mid-batch must reject the entire batch atomically.
    let bad_batch = vec![
        NewLogin {
            origin: &origin,
            username: "good",
            password: "valid-password",
        },
        NewLogin {
            origin: &origin,
            username: "bad",
            password: "",
        },
    ];
    assert!(matches!(
        store.save_new_logins(&bad_batch),
        Err(VaultError::InvalidArgument(_))
    ));
    assert!(store.list(None).is_empty());

    // Bad condition: read-only fallback mode refuses persist and rolls back in-memory state.
    store
        .save("https://rollback.example", "seed", "seed-pw")
        .unwrap();
    let fallback = VaultStore::from_legacy(
        LegacyStore::load_fallback(dir.path(), &keystore).expect("fallback opens"),
    );
    let good_batch = vec![NewLogin {
        origin: &origin,
        username: "new-user",
        password: "new-password",
    }];
    assert!(matches!(
        fallback.save_new_logins(&good_batch),
        Err(VaultError::MigrationFailed(_))
    ));
    assert_eq!(
        fallback.list(None).len(),
        1,
        "failed persist must roll back in-memory items"
    );
}

#[test]
fn unified_classify_many_fetches_broker_list_once_and_import_dedups() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let list_calls = Arc::new(AtomicUsize::new(0));
    let import_calls = Arc::new(AtomicUsize::new(0));
    let mut seeded = Vec::new();
    for i in 0..50 {
        seeded.push(serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "kind": "login",
            "title": format!("user-{i}"),
            "origin": format!("https://site-{i}.example"),
            "version": i as i64 + 1,
        }));
    }
    let owner = CountingMockOwner::new(seeded, Arc::clone(&list_calls), Arc::clone(&import_calls));
    let store = VaultStore::connect(Box::new(owner)).expect("connect");
    assert_eq!(
        list_calls.load(Ordering::SeqCst),
        1,
        "connect calls items.list once"
    );

    let origins: Vec<CredentialOrigin> = (0..200)
        .map(|i| canonicalize_origin(&format!("https://site-{i}.example")).unwrap())
        .collect();
    let usernames: Vec<String> = (0..200).map(|i| format!("user-{i}")).collect();
    let candidates: Vec<NewLogin<'_>> = (0..200)
        .map(|i| NewLogin {
            origin: &origins[i],
            username: &usernames[i],
            password: "pw",
        })
        .collect();

    let kinds = store.classify_many(&candidates).unwrap();
    assert_eq!(
        list_calls.load(Ordering::SeqCst),
        2,
        "classify_many must issue exactly 1 items.list IPC call for 200 logins"
    );
    assert_eq!(kinds.len(), 200);
    assert!(kinds[..50]
        .iter()
        .all(|k| matches!(k, SaveKind::Update { .. })));
    assert!(kinds[50..].iter().all(|k| matches!(k, SaveKind::New)));

    let counts = store.save_new_logins(&candidates).unwrap();
    assert_eq!(counts.imported, 150);
    assert_eq!(counts.skipped_duplicates, 50);
    assert_eq!(list_calls.load(Ordering::SeqCst), 3);
    assert_eq!(import_calls.load(Ordering::SeqCst), 1);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_legacy_vault_batch_import() {
    let dir = tempfile::tempdir().unwrap();
    let keystore = MemoryKeyStore::default();
    let store = open(dir.path(), &keystore);
    let n = 1_000usize;
    let origins: Vec<CredentialOrigin> = (0..n)
        .map(|i| canonicalize_origin(&format!("https://bench-{i}.example")).unwrap())
        .collect();
    let usernames: Vec<String> = (0..n).map(|i| format!("user-{i}")).collect();
    let batch: Vec<NewLogin<'_>> = (0..n)
        .map(|i| NewLogin {
            origin: &origins[i],
            username: &usernames[i],
            password: "bench-password-1234",
        })
        .collect();

    let start = std::time::Instant::now();
    let counts = store.save_new_logins(&batch).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(counts.imported, n);
    println!(
        "10WH_BENCH legacy_vault_save_new_batch n={n} imported={} elapsed_ms={elapsed_ms:.3}",
        counts.imported
    );
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_unified_vault_classify_and_import() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let list_calls = Arc::new(AtomicUsize::new(0));
    let import_calls = Arc::new(AtomicUsize::new(0));
    let existing = 500usize;
    let incoming = 1_000usize;
    let seeded: Vec<serde_json::Value> = (0..existing)
        .map(|i| {
            serde_json::json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "kind": "login",
                "title": format!("user-{i}"),
                "origin": format!("https://bench-{i}.example"),
                "version": i as i64 + 1,
            })
        })
        .collect();
    let owner = CountingMockOwner::new(seeded, Arc::clone(&list_calls), Arc::clone(&import_calls));
    let store = VaultStore::connect(Box::new(owner)).expect("connect");

    let origins: Vec<CredentialOrigin> = (0..incoming)
        .map(|i| canonicalize_origin(&format!("https://bench-{i}.example")).unwrap())
        .collect();
    let usernames: Vec<String> = (0..incoming).map(|i| format!("user-{i}")).collect();
    let candidates: Vec<NewLogin<'_>> = (0..incoming)
        .map(|i| NewLogin {
            origin: &origins[i],
            username: &usernames[i],
            password: "bench-password-1234",
        })
        .collect();

    let start = std::time::Instant::now();
    let kinds = store.classify_many(&candidates).unwrap();
    let new_only: Vec<NewLogin<'_>> = candidates
        .iter()
        .copied()
        .zip(kinds)
        .filter_map(|(login, kind)| matches!(kind, SaveKind::New).then_some(login))
        .collect();
    let counts = store.save_new_logins(&new_only).unwrap();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
    let total_list_calls = list_calls.load(Ordering::SeqCst);
    assert_eq!(counts.imported, incoming - existing);
    assert_eq!(total_list_calls, 3);
    println!(
        "10WH_BENCH unified_vault_classify_import n={incoming} existing={existing} list_calls={total_list_calls} elapsed_ms={elapsed_ms:.3}"
    );
}
