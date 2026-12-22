//! Tests for cloud provider secrets: migration merge, presence ordering, cache precedence.
//!
//! These run against a real `Broker` in a temp home with `ScriptedPresence`, so every assertion
//! crosses the same boundary the daemon uses: owner operations for writes, one presence
//! confirmation for a value read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::{Broker, BrokerConfig};
use keyferryx_core::store::ItemKind;

use super::*;
use ferryx_foundation::cloud_secrets::ALLOWED_KEYS;

struct FakeKeyring {
    values: std::sync::Mutex<BTreeMap<String, String>>,
    deleted: std::sync::Mutex<Vec<String>>,
}

impl FakeKeyring {
    fn with(provider: &str, value: &str) -> Self {
        let mut values = BTreeMap::new();
        values.insert(provider.to_owned(), value.to_owned());
        Self {
            values: std::sync::Mutex::new(values),
            deleted: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn empty() -> Self {
        Self {
            values: std::sync::Mutex::new(BTreeMap::new()),
            deleted: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl KeyringBackend for FakeKeyring {
    fn get(&self, provider: &str) -> Option<String> {
        self.values
            .lock()
            .expect("keyring poisoned")
            .get(provider)
            .cloned()
    }

    fn delete(&self, provider: &str) -> Result<(), String> {
        self.values
            .lock()
            .expect("keyring poisoned")
            .remove(provider);
        self.deleted
            .lock()
            .expect("keyring poisoned")
            .push(provider.to_owned());
        Ok(())
    }
}

fn test_home(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferryx-cloud-secrets-{name}-{}",
        std::process::id()
    ))
}

/// Starts a broker whose presence answers come from `outcomes`.
#[cfg(target_os = "linux")]
async fn start_broker(
    home: &Path,
    outcomes: Vec<Result<PresenceMethod, PresenceError>>,
) -> Arc<Broker> {
    let _ = std::fs::remove_dir_all(home);
    std::fs::create_dir_all(home).expect("create home");
    #[cfg(target_os = "linux")]
    unsafe {
        std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
    }
    let store = identity_store(home).expect("identity store");
    let device = device_id(home).expect("device id");
    let presence = Arc::new(ScriptedPresence::new(outcomes));
    Broker::start(
        BrokerConfig::new(home.to_path_buf(), device, store),
        presence,
    )
    .expect("broker start")
}

fn env_fixture(home: &Path, text: &str) -> PathBuf {
    let path = home.join("compute-secrets.env");
    std::fs::write(&path, text).expect("write fixture");
    path
}

#[test]
fn provider_for_key_covers_every_allowed_key_except_the_pair_without_an_owner() {
    for key in ALLOWED_KEYS {
        assert!(
            provider_for_key(key).is_some(),
            "allowed key {key} has no provider, so migration would silently drop it"
        );
    }
}

#[test]
fn payload_round_trips_and_only_carries_the_keys_it_was_given() {
    let payload = render_payload(&[("BL_API_KEY", "a"), ("BL_WORKSPACE", "ws")]);
    let parsed = parse_item_payload(&payload);
    assert_eq!(parsed.get("BL_API_KEY").map(String::as_str), Some("a"));
    assert_eq!(parsed.get("BL_WORKSPACE").map(String::as_str), Some("ws"));
    assert_eq!(parsed.len(), 2);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn migration_writes_one_item_per_provider_and_leaves_the_file_alone() {
    let home = test_home("migrate-basic");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 4]).await;
    let path = env_fixture(
        &home,
        "DAYTONA_API_KEY=dtn_1\nBL_API_KEY=bl_1\nBL_WORKSPACE=ws_1\n",
    );

    let report = migrate_env_file(&broker, &path, false, &FakeKeyring::empty()).expect("migrate");
    assert_eq!(report.migrated, 2, "daytona and blaxel");
    assert_eq!(report.skipped, 0);
    assert_eq!(report.cleaned_up, 0);

    let items = broker.owner_items_list().expect("list");
    let titles: Vec<&str> = items.iter().map(|item| item.title.as_str()).collect();
    assert!(titles.contains(&"ferryx-cloud:daytona"));
    assert!(titles.contains(&"ferryx-cloud:blaxel"));
    for item in &items {
        assert!(
            item.tags.iter().any(|tag| tag == CLOUD_PROVIDER_TAG),
            "{:?}",
            item.tags
        );
        assert_eq!(item.kind, ItemKind::ApiKey);
    }

    assert!(
        path.exists(),
        "migration must never rewrite or delete the plaintext file"
    );
    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_second_import_adds_the_key_the_first_one_did_not_have() {
    let home = test_home("migrate-merge");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 8]).await;

    let first = env_fixture(&home, "BL_API_KEY=bl_1\n");
    let report = migrate_env_file(&broker, &first, false, &FakeKeyring::empty()).expect("first");
    assert_eq!(report.migrated, 1);

    let second = home.join("second.env");
    std::fs::write(&second, "BL_API_KEY=bl_1\nBL_WORKSPACE=ws_1\n").expect("fixture");
    let report = migrate_env_file(&broker, &second, false, &FakeKeyring::empty()).expect("second");
    assert_eq!(
        report.migrated, 1,
        "the missing key is merged into the existing item"
    );
    assert_eq!(report.skipped, 0);

    let items = broker.owner_items_list().expect("list");
    let blaxel: Vec<_> = items
        .iter()
        .filter(|item| item.title == "ferryx-cloud:blaxel")
        .collect();
    assert_eq!(blaxel.len(), 1, "one item per provider, never a duplicate");

    let revealed = broker.owner_reveal(&blaxel[0].id).expect("reveal");
    let parsed = parse_item_payload(revealed.as_str());
    assert_eq!(parsed.get("BL_API_KEY").map(String::as_str), Some("bl_1"));
    assert_eq!(
        parsed.get("BL_WORKSPACE").map(String::as_str),
        Some("ws_1"),
        "the later import must not drop the earlier key"
    );

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_complete_reimport_is_skipped() {
    let home = test_home("migrate-skip");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 8]).await;
    let path = env_fixture(&home, "DAYTONA_API_KEY=dtn_1\n");

    let first = migrate_env_file(&broker, &path, false, &FakeKeyring::empty()).expect("first");
    assert_eq!(first.migrated, 1);
    let second = migrate_env_file(&broker, &path, false, &FakeKeyring::empty()).expect("second");
    assert_eq!(second.migrated, 0);
    assert_eq!(second.skipped, 1);

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn cleanup_removes_the_legacy_entry_only_when_asked() {
    let home = test_home("migrate-cleanup");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 4]).await;
    let path = env_fixture(&home, "DAYTONA_API_KEY=dtn_1\n");

    let kept = FakeKeyring::with("daytona", "DAYTONA_API_KEY=old");
    let report = migrate_env_file(&broker, &path, false, &kept).expect("migrate");
    assert_eq!(report.cleaned_up, 0);
    assert!(kept.deleted.lock().expect("deleted").is_empty());

    let cleaned = FakeKeyring::with("daytona", "DAYTONA_API_KEY=old");
    let report = migrate_env_file(&broker, &path, true, &cleaned).expect("migrate cleanup");
    assert_eq!(report.cleaned_up, 1);
    assert_eq!(
        cleaned.deleted.lock().expect("deleted").as_slice(),
        ["daytona".to_owned()]
    );

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_missing_env_file_is_an_error_rather_than_an_empty_report() {
    let home = test_home("migrate-missing");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted)]).await;
    let missing = home.join("does-not-exist.env");

    let error = migrate_env_file(&broker, &missing, false, &FakeKeyring::empty())
        .expect_err("missing file");
    assert!(matches!(error, CloudSecretsError::Read(_)), "{error:?}");

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn reveal_prompts_once_before_decrypting_and_returns_every_allowed_key() {
    let home = test_home("reveal");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 4]).await;
    let path = env_fixture(&home, "DAYTONA_API_KEY=dtn_1\nE2B_API_KEY=e2b_1\n");
    migrate_env_file(&broker, &path, false, &FakeKeyring::empty()).expect("migrate");

    let identity = broker_identity(&home);
    let presence = ScriptedPresence::new(vec![Ok(PresenceMethod::Scripted)]);
    let policy = internal_authorized_policy(&broker).expect("policy");
    let values = reveal_with_presence(&home, &identity, &presence, &policy).expect("reveal");

    assert_eq!(
        values.get("DAYTONA_API_KEY").map(String::as_str),
        Some("dtn_1")
    );
    assert_eq!(values.get("E2B_API_KEY").map(String::as_str), Some("e2b_1"));

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_policy_without_the_internal_rule_decrypts_no_provider_value() {
    // The rule is the gate, not a comment: with only a policy that names some other principal,
    // every cloud item evaluates to `Ask` and nothing is decrypted. Without this, the signed rule
    // could be dropped and reads would keep working, which is the deviation being fixed.
    let home = test_home("reveal-unauthorized");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 3]).await;
    let path = env_fixture(&home, "DAYTONA_API_KEY=dtn_1\n");
    migrate_env_file(&broker, &path, false, &FakeKeyring::empty()).expect("migrate");

    let identity = broker_identity(&home);
    let presence = ScriptedPresence::new(vec![Ok(PresenceMethod::Scripted)]);
    let other_principal_only = r#"
[[rule]]
action = "allow"
[rule.match]
principal = "ferryx:ws1:sess1"
machine = "*"
item = "*"
purpose = "*"
"#;
    let values = reveal_with_presence(&home, &identity, &presence, other_principal_only)
        .expect("reveal runs");
    assert!(
        values.is_empty(),
        "an item no rule allows the internal principal must not be decrypted: {values:?}"
    );

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

// Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_denied_prompt_returns_no_values_at_all() {
    let home = test_home("reveal-denied");
    let broker = start_broker(&home, vec![Ok(PresenceMethod::Scripted); 2]).await;
    let path = env_fixture(&home, "DAYTONA_API_KEY=dtn_1\n");
    migrate_env_file(&broker, &path, false, &FakeKeyring::empty()).expect("migrate");

    let identity = broker_identity(&home);
    let presence = ScriptedPresence::new(vec![Err(PresenceError::Denied)]);
    let policy = internal_authorized_policy(&broker).expect("policy");
    let error = reveal_with_presence(&home, &identity, &presence, &policy)
        .expect_err("denied reveal must not return a map");
    assert!(
        matches!(error, CloudSecretsError::PresenceDenied),
        "{error:?}"
    );

    broker.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&home);
}

/// The revealed-value cache is one per process, so the tests that fill or clear it take turns.
fn exclusive_cache() -> std::sync::MutexGuard<'static, ()> {
    static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn the_cache_decides_a_synchronous_read_without_touching_the_store() {
    let _cache = exclusive_cache();
    cache_clear();
    assert_eq!(cached("DAYTONA_API_KEY"), None);
    assert!(!cache_is_populated());

    cache_install(BTreeMap::from([(
        "DAYTONA_API_KEY".to_owned(),
        "from-vault".to_owned(),
    )]));
    assert_eq!(cached("DAYTONA_API_KEY").as_deref(), Some("from-vault"));
    assert!(cache_is_populated());
    assert_eq!(cached("E2B_API_KEY"), None, "only revealed keys are served");

    cache_clear();
    assert_eq!(cached("DAYTONA_API_KEY"), None);
}

#[test]
fn an_existing_policy_survives_the_cloud_rule_being_added() {
    const EXISTING: &str = r#"
[[rule]]
action = "allow"
[rule.match]
principal = "ferryx:ws1:sess1"
machine = "*"
item = "*"
purpose = "exec"
"#;
    let merged = merge_internal_rule(EXISTING).expect("merge");
    let policy = keyferryx_core::policy::Policy::from_toml(&merged).expect("merged parses");
    assert_eq!(policy.rule_count(), 2, "the existing rule survives");
    assert!(
        merged.contains("ferryx:ws1:sess1"),
        "the agent rule is not replaced"
    );
    assert!(
        merged.contains(INTERNAL_CLOUD_PRINCIPAL),
        "the cloud rule was added"
    );
}

#[test]
fn merging_twice_does_not_grow_the_policy() {
    let once = merge_internal_rule("").expect("first merge");
    let twice = merge_internal_rule(&once).expect("second merge");
    assert_eq!(once, twice, "repeated migration must be idempotent");
    let policy = keyferryx_core::policy::Policy::from_toml(&twice).expect("parses");
    assert_eq!(policy.rule_count(), 1);
}

#[test]
fn an_agent_principal_never_matches_the_internal_rule() {
    use keyferryx_core::policy::{
        Policy, PolicyDecision, PolicyEngine, PolicyPurposeKind, PolicyRequest,
    };
    use uuid::Uuid;

    let policy = Policy::from_toml(&merge_internal_rule("").expect("merge")).expect("policy");
    let engine = PolicyEngine::new(&policy);
    let request = PolicyRequest {
        principal: "ferryx:ws1:sess1".to_owned(),
        machine: "test-machine".to_owned(),
        item_id: Uuid::nil(),
        item_tags: vec![CLOUD_PROVIDER_TAG.to_owned(), "daytona".to_owned()],
        purpose_kind: PolicyPurposeKind::Exec,
        is_interpreter_exec: false,
    };
    assert!(
        matches!(engine.evaluate(&request), PolicyDecision::Ask { .. }),
        "an agent must be asked, never allowed by the internal rule"
    );
}

#[test]
fn a_damaged_policy_is_refused_rather_than_overwritten() {
    // Merging into text that does not parse must fail; otherwise the cloud rule would silently
    // replace a working policy with a one-rule document.
    let error = merge_internal_rule("this is not toml").expect_err("invalid input");
    assert!(
        matches!(error, CloudSecretsError::PolicyMerge(_)),
        "{error:?}"
    );
}

#[test]
fn the_internal_rule_names_the_tag_and_the_internal_principal() {
    assert!(INTERNAL_CLOUD_RULE.contains(INTERNAL_CLOUD_PRINCIPAL));
    assert!(INTERNAL_CLOUD_RULE.contains(&format!("tag:{CLOUD_PROVIDER_TAG}")));
    assert_eq!(CLOUD_PROVIDER_TAG, "cloud-host");
    assert!(item_title("daytona").starts_with(ITEM_TITLE_PREFIX));
    assert_ne!(item_title("daytona"), item_title("e2b"));
}

fn broker_identity(home: &Path) -> keyferryx_core::identity::Identity {
    let store = identity_store(home).expect("identity store");
    let device = device_id(home).expect("device id");
    keyferryx_core::identity::load_for_broker(store.as_ref(), device).expect("identity")
}

#[test]
fn concurrent_first_reads_share_one_reveal() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    let _cache = exclusive_cache();
    cache_clear();
    let reveals = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(Barrier::new(4));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let reveals = Arc::clone(&reveals);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                cached_or_reveal_with(|| {
                    reveals.fetch_add(1, Ordering::SeqCst);
                    let values = BTreeMap::from([("E2B_API_KEY".to_owned(), "k".to_owned())]);
                    cache_install(values.clone());
                    Ok(values)
                })
                .expect("reveal")
            })
        })
        .collect();
    for reader in readers {
        assert_eq!(
            reader
                .join()
                .expect("reader")
                .get("E2B_API_KEY")
                .map(String::as_str),
            Some("k")
        );
    }
    assert_eq!(
        reveals.load(Ordering::SeqCst),
        1,
        "one prompt for every concurrent reader"
    );
    cache_clear();
}
