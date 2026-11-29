//! Tests for provider-scoped cloud secret migration and lookup.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use keyferryx_core::policy::{
    Policy, PolicyDecision, PolicyEngine, PolicyPurposeKind, PolicyRequest,
};
use keyferryx_core::presence::{Presence, PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::Broker;
use keyferryx_core::store::types::ItemKind;
use uuid::Uuid;

use crate::vault::cloud_secrets::{
    item_title, load_key_from_store, load_provider_secret, migrate_env_file_with, LegacyReader,
    CloudSecretLookup, CLOUD_PROVIDER_TAG, INTERNAL_CLOUD_POLICY, INTERNAL_CLOUD_PRINCIPAL,
    KeyringBackend, VaultStore,
};

struct FakeKeyring {
    values: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    deleted: std::sync::Mutex<Vec<String>>,
}

impl FakeKeyring {
    fn with(provider: &str, value: &str) -> Self {
        let mut values = std::collections::BTreeMap::new();
        values.insert(provider.to_owned(), value.to_owned());
        Self {
            values: std::sync::Mutex::new(values),
            deleted: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl KeyringBackend for FakeKeyring {
    fn get(&self, provider: &str) -> Option<String> {
        self.values.lock().expect("keyring poisoned").get(provider).cloned()
    }

    fn delete(&self, provider: &str) -> Result<(), String> {
        self.values.lock().expect("keyring poisoned").remove(provider);
        self.deleted.lock().expect("keyring poisoned").push(provider.to_owned());
        Ok(())
    }
}

fn test_home(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ferryx-cloud-secrets-{name}-{}", std::process::id()))
}

async fn start_broker(home: &Path, allow_presence: bool) -> Arc<Broker> {
    #[cfg(target_os = "linux")]
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
    let outcomes = if allow_presence {
        vec![Ok(PresenceMethod::Scripted)]
    } else {
        vec![Err(PresenceError::Denied)]
    };
    let presence: Arc<dyn Presence> = Arc::new(ScriptedPresence::new(outcomes));
    let store = keyferryx_core::service::identity_store(home).expect("identity store");
    let device = keyferryx_core::service::device_id(home).expect("device id");
    Broker::start(
        keyferryx_core::service::BrokerConfig::new(home.to_path_buf(), device, store),
        presence,
    )
    .expect("start broker")
}

fn env_fixture(home: &Path) -> PathBuf {
    let path = home.join("compute-secrets.env");
    std::fs::write(&path, "DAYTONA_API_KEY=dt-canary\nE2B_API_KEY=e2b-canary\nUNKNOWN_KEY=x\n")
        .expect("env fixture");
    path
}

#[tokio::test]
async fn migrate_writes_provider_items_and_never_rewrites_the_env_file() {
    let home = test_home("migrate");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let broker = start_broker(&home, true).await;
    let path = env_fixture(&home);
    let before = std::fs::read(&path).unwrap();
    let keyring = FakeKeyring::with("daytona", "legacy-canary");

    let report = migrate_env_file_with(&broker, &path, false, &keyring).unwrap();
    assert_eq!((report.migrated, report.skipped, report.cleaned_up), (2, 0, 0));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(keyring.deleted.lock().unwrap().is_empty());

    let handle = VaultStore::open(&broker).unwrap();
    let found = handle
        .with_store(|store| {
            store.list().unwrap().into_iter().find(|entry| entry.title == item_title("daytona"))
        })
        .unwrap()
        .expect("daytona item");
    assert_eq!(found.kind, ItemKind::ApiKey);
    assert_eq!(found.tags, vec![CLOUD_PROVIDER_TAG, "daytona"]);
    broker.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn re_migration_is_idempotent_and_cleanup_is_opt_in() {
    let home = test_home("idempotent");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let broker = start_broker(&home, true).await;
    let path = env_fixture(&home);
    let keyring = FakeKeyring::with("daytona", "legacy-canary");

    assert_eq!(migrate_env_file_with(&broker, &path, false, &keyring).unwrap().migrated, 2);
    let second = migrate_env_file_with(&broker, &path, false, &keyring).unwrap();
    assert_eq!((second.migrated, second.skipped, second.cleaned_up), (0, 2, 0));
    assert!(keyring.deleted.lock().unwrap().is_empty());

    let third = migrate_env_file_with(&broker, &path, true, &keyring).unwrap();
    assert_eq!((third.migrated, third.skipped, third.cleaned_up), (0, 2, 1));
    assert_eq!(keyring.deleted.lock().unwrap().as_slice(), &["daytona".to_owned()]);
    broker.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn vault_lookup_wins_and_wrong_provider_item_is_ignored() {
    let home = test_home("lookup");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let broker = start_broker(&home, true).await;
    let path = env_fixture(&home);
    migrate_env_file_with(&broker, &path, false, &FakeKeyring::with("e2b", "legacy")).unwrap();

    let handle = VaultStore::open(&broker).unwrap();
    assert_eq!(
        handle
            .with_store(|store| load_key_from_store(store, "DAYTONA_API_KEY"))
            .unwrap()
            .as_deref(),
        Some("dt-canary")
    );
    assert_eq!(
        handle
            .with_store(|store| load_provider_secret(store, "e2b", "DAYTONA_API_KEY"))
            .unwrap(),
        None
    );
    broker.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn legacy_keyring_is_read_only_and_only_used_as_fallback() {
    let keyring = Arc::new(FakeKeyring::with("daytona", "DAYTONA_API_KEY=legacy-value"));
    let reader = LegacyReader::new(keyring.clone());
    assert_eq!(reader.secret("DAYTONA_API_KEY").as_deref(), Some("legacy-value"));
    assert_eq!(reader.secret("E2B_API_KEY"), None);
    assert!(keyring.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn migration_requires_os_presence() {
    let home = test_home("presence");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let broker = start_broker(&home, false).await;
    let path = env_fixture(&home);
    assert!(migrate_env_file_with(&broker, &path, false, &FakeKeyring::with("daytona", "x")).is_err());
    broker.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn agent_principal_cannot_match_internal_cloud_policy() {
    let policy = Policy::from_toml(INTERNAL_CLOUD_POLICY).expect("internal policy");
    let engine = PolicyEngine::new(&policy);
    let request = PolicyRequest {
        principal: "ferryx:ws1:sess1".to_owned(),
        machine: "test-machine".to_owned(),
        item_id: Uuid::nil(),
        item_tags: vec![CLOUD_PROVIDER_TAG.to_owned(), "daytona".to_owned()],
        purpose_kind: PolicyPurposeKind::Exec,
        is_interpreter_exec: false,
    };
    assert!(matches!(engine.evaluate(&request), PolicyDecision::Ask { .. }));
    assert_ne!("ferryx:ws1:sess1", INTERNAL_CLOUD_PRINCIPAL);
}

#[test]
fn provider_items_and_legacy_accounts_use_distinct_names() {
    assert_eq!(item_title("daytona"), "ferryx-cloud:daytona");
    assert_eq!(crate::vault::cloud_secrets::legacy_account("daytona"), "ferryx.cloud.provider.daytona");
    assert_ne!(item_title("e2b"), item_title("daytona"));
}
