use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct MemoryKeystore(Mutex<HashMap<String, Vec<u8>>>);

impl KeyStore for MemoryKeystore {
    fn backend(&self) -> &'static str {
        "memory"
    }
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, keystore::KeystoreError> {
        Ok(self.0.lock().unwrap().get(account).cloned())
    }
    fn store(&self, account: &str, secret: &[u8]) -> Result<(), keystore::KeystoreError> {
        self.0
            .lock()
            .unwrap()
            .insert(account.into(), secret.to_vec());
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<(), keystore::KeystoreError> {
        self.0.lock().unwrap().remove(account);
        Ok(())
    }
}

#[test]
fn the_store_key_is_created_once_and_then_reused() {
    let keystore = MemoryKeystore::default();
    let first = store_key(&keystore).unwrap();
    let second = store_key(&keystore).unwrap();
    assert_eq!(first, second);
    assert_ne!(first, [0u8; 32]);
}

#[test]
fn a_malformed_key_is_reported_and_never_replaced() {
    let keystore = MemoryKeystore::default();
    keystore.store(KEY_ACCOUNT, b"short").unwrap();
    let error = store_key(&keystore).unwrap_err();
    assert_eq!(error.code.to_string(), "MAIL_CORRUPTED");
    assert_eq!(keystore.load(KEY_ACCOUNT).unwrap().unwrap(), b"short");
}

#[test]
fn open_failures_back_off_from_two_seconds_to_a_minute() {
    assert_eq!(open_backoff(1), Duration::from_secs(2));
    assert_eq!(open_backoff(2), Duration::from_secs(4));
    assert_eq!(open_backoff(5), Duration::from_secs(32));
    assert_eq!(open_backoff(6), Duration::from_secs(60));
    assert_eq!(open_backoff(u32::MAX), Duration::from_secs(60));
}

#[test]
fn the_import_only_takes_the_clis_private_copy() {
    let root = std::env::temp_dir().join(format!(
        "ferryx-mail-import-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let staging = root.join("ferryx-maho-import-abc123");
    std::fs::create_dir_all(&staging).unwrap();
    let copy = staging.join("plain.db");
    std::fs::write(&copy, b"db").unwrap();
    assert_eq!(import_copy_path(&copy).unwrap(), copy);

    let elsewhere = root.join("notes.db");
    std::fs::write(&elsewhere, b"x").unwrap();
    assert!(
        import_copy_path(&elsewhere).is_err(),
        "any other file is refused"
    );
    let wrong_dir = root.join("plain.db");
    std::fs::write(&wrong_dir, b"x").unwrap();
    assert!(
        import_copy_path(&wrong_dir).is_err(),
        "the private staging directory is required"
    );
    assert!(
        import_copy_path(Path::new("ferryx-maho-import-x/plain.db")).is_err(),
        "relative paths are refused"
    );
    assert!(import_copy_path(&staging.join("missing").join("plain.db")).is_err());
    #[cfg(unix)]
    {
        let linked = root.join("ferryx-maho-import-link");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&elsewhere, linked.join("plain.db")).unwrap();
        assert!(
            import_copy_path(&linked.join("plain.db")).is_err(),
            "a link to another file is refused"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn only_sending_methods_get_an_idempotency_key() {
    let send = serde_json::json!(["SendEmail", "{\"to\":[\"a@b\"]}"]);
    assert!(send_dedupe_key("CallBackend", &send).is_some());
    assert!(send_dedupe_key("CallBackend", &serde_json::json!(["AgentSendEmail", "{}"])).is_some());
    assert!(send_dedupe_key("SendEmail", &serde_json::json!(["{}"])).is_some());
    assert!(send_dedupe_key("CallBackend", &serde_json::json!(["ListOutbox", "{}"])).is_none());
    assert!(send_dedupe_key("ListEmails", &serde_json::json!(["a", "f", 50, 0])).is_none());
    assert_eq!(
        send_dedupe_key("CallBackend", &send),
        send_dedupe_key("CallBackend", &send.clone())
    );
    let other = serde_json::json!(["SendEmail", "{\"to\":[\"c@d\"]}"]);
    assert_ne!(
        send_dedupe_key("CallBackend", &send),
        send_dedupe_key("CallBackend", &other)
    );
}

#[tokio::test]
async fn an_identical_retry_joins_the_running_send_and_then_replays_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let key = [42u8; 32];
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let first = tokio::spawn(deduplicated(key, async move {
        RUNS.fetch_add(1, Ordering::SeqCst);
        let _ = released.await;
        Ok(serde_json::json!({"status": "sent"}))
    }));
    tokio::task::yield_now().await;
    while !matches!(sends().get(&key), Some(SendSlot::Running(_))) {
        tokio::task::yield_now().await;
    }
    let joined = tokio::spawn(deduplicated(key, async {
        RUNS.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::json!({"status": "second"}))
    }));
    tokio::task::yield_now().await;
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap().unwrap()["status"], "sent");
    assert_eq!(joined.await.unwrap().unwrap()["status"], "sent");
    let replayed = deduplicated(key, async {
        RUNS.fetch_add(1, Ordering::SeqCst);
        Ok(serde_json::json!({"status": "third"}))
    })
    .await
    .unwrap();
    assert_eq!(replayed["status"], "sent");
    assert_eq!(RUNS.load(Ordering::SeqCst), 1, "the message was sent once");
}

#[tokio::test]
async fn a_failed_send_is_forgotten_so_a_retry_sends_again() {
    let key = [7u8; 32];
    let failed = deduplicated(key, async { Err(IpcError::internal("smtp down")) }).await;
    assert!(failed.is_err());
    let retried = deduplicated(key, async { Ok(serde_json::json!({"status": "sent"})) })
        .await
        .unwrap();
    assert_eq!(retried["status"], "sent");
}
