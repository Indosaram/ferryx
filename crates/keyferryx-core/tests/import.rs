//! Importer tests: KDBX roundtrip, Bitwarden plain/encrypted, owner-gated import.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{DeviceId, FileStore, MemoryStore};
use keyferryx_core::import::{parse_import, ImportFormat};
use keyferryx_core::presence::{PresenceError, PresenceMethod, ScriptedPresence};
use keyferryx_core::service::{Broker, BrokerConfig, Envelope};
use keyferryx_core::store::{ItemKind, SecretString};
use serde_json::{json, Value};

const BITWARDEN_PLAIN: &str = include_str!("fixtures/bitwarden_plain.json");
const BITWARDEN_ENCRYPTED: &str = include_str!("fixtures/bitwarden_encrypted.json");
const BITWARDEN_PASSWORD: &str = "vault-password";
const KDBX_PASSWORD: &str = "kfx-kdbx-password";

struct Harness {
    home: PathBuf,
    broker: Arc<Broker>,
}

impl Harness {
    fn with_presence(presence: Arc<ScriptedPresence>) -> Self {
        let home = std::env::temp_dir().join(format!("kfx-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).expect("create home");
        let config = if cfg!(target_os = "linux") {
            // The broker identity is created in this test process, so it needs the same
            // explicit fallback opt-in the CLI child gets; otherwise FileStore::new refuses.
            std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
            let store = Arc::new(FileStore::new(&home).expect("identity store"));
            BrokerConfig::new(home.clone(), DeviceId::new(), store)
        } else {
            BrokerConfig::new(
                home.clone(),
                DeviceId::new(),
                Arc::new(MemoryStore::default()),
            )
        }
        .presence_timeout(Duration::from_millis(500));
        let broker = Broker::start(config, presence).expect("broker start");
        Self { home, broker }
    }

    fn accepting() -> Self {
        Self::with_presence(Arc::new(ScriptedPresence::new(
            std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(16),
        )))
    }

    fn denying() -> Self {
        Self::with_presence(Arc::new(ScriptedPresence::new(
            std::iter::repeat_with(|| Err(PresenceError::Denied)).take(16),
        )))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn assert_secret(value: &SecretString, expected: &str) {
    assert_eq!(value.expose_secret(), expected);
}

#[test]
fn bitwarden_plain_import_maps_login_note_and_card() {
    let items = parse_import(
        ImportFormat::Bitwarden,
        BITWARDEN_PLAIN.as_bytes(),
        "",
        None,
    )
    .expect("parse plain export");
    assert_eq!(items.len(), 3);
    let login = &items[0].item;
    assert_eq!(login.title, "GitHub");
    assert_eq!(login.kind, ItemKind::Login);
    assert_secret(login.username.as_ref().expect("username"), "octo");
    assert_secret(&login.secret, "gh-pw-1");
    assert_eq!(login.origin.as_deref(), Some("https://github.com"));
    assert_eq!(login.tags, vec!["Work"]);
    assert_secret(login.fields.get("pin").expect("custom field"), "4242");
    assert_eq!(items[1].item.kind, ItemKind::Note);
    assert_secret(&items[1].item.secret, "1111-2222");
    assert!(items[2].item.fields.contains_key("identity"));
    assert_eq!(items[0].id, items[0].item.id);
}

#[test]
fn bitwarden_encrypted_import_roundtrips_the_fixture() {
    let items = parse_import(
        ImportFormat::Bitwarden,
        BITWARDEN_ENCRYPTED.as_bytes(),
        BITWARDEN_PASSWORD,
        None,
    )
    .expect("parse encrypted export");
    assert_eq!(items.len(), 3);
    let login = &items[0].item;
    assert_eq!(login.title, "GitHub");
    assert_secret(&login.secret, "gh-pw-1");
    assert_secret(login.fields.get("pin").expect("pin field"), "4242");
}

#[test]
fn bitwarden_encrypted_import_fails_on_wrong_password_or_tampered_mac() {
    let wrong = parse_import(
        ImportFormat::Bitwarden,
        BITWARDEN_ENCRYPTED.as_bytes(),
        "wrong-password",
        None,
    );
    assert!(wrong.is_err(), "wrong password must fail");
    let tampered =
        BITWARDEN_ENCRYPTED.replace("passwordProtected\": true", "passwordProtected\": false");
    let result = parse_import(
        ImportFormat::Bitwarden,
        tampered.as_bytes(),
        BITWARDEN_PASSWORD,
        None,
    );
    assert!(result.is_ok(), "metadata-only edits do not alter the MAC");
    let mut value: Value = serde_json::from_str(BITWARDEN_ENCRYPTED).expect("parse JSON");
    let mut data = value["data"].as_str().expect("data").to_owned();
    data.push('x');
    value["data"] = json!(data);
    let result = parse_import(
        ImportFormat::Bitwarden,
        serde_json::to_vec(&value).expect("serialize").as_slice(),
        BITWARDEN_PASSWORD,
        None,
    );
    assert!(result.is_err(), "tampered ciphertext must fail MAC");
}

#[test]
fn kdbx_import_roundtrips_a_generated_database() {
    let entries = vec![
        (
            "KeePass entry".to_owned(),
            "kp-user".to_owned(),
            "kp-secret".to_owned(),
            "Work".to_owned(),
        ),
        (
            "Second entry".to_owned(),
            "second".to_owned(),
            "second-secret".to_owned(),
            "Other".to_owned(),
        ),
    ];
    let bytes =
        keyferryx_core::import::kdbx::build_kdbx_fixture(&entries, None).expect("build KDBX");
    let items = parse_import(ImportFormat::Kdbx, &bytes, KDBX_PASSWORD, None).expect("parse KDBX");
    assert_eq!(items.len(), 2);
    let first = items
        .iter()
        .find(|item| item.item.title == "KeePass entry")
        .expect("first entry");
    assert_secret(first.item.username.as_ref().expect("username"), "kp-user");
    assert_secret(&first.item.secret, "kp-secret");
    assert!(first.item.tags.contains(&"Work".to_owned()));
    assert_eq!(first.item.origin.as_deref(), Some("https://example.test"));
    let wrong = parse_import(ImportFormat::Kdbx, &bytes, "wrong-password", None);
    assert!(wrong.is_err(), "wrong KDBX password must fail");
}

#[tokio::test]
async fn owner_import_preserves_items_and_denial_leaves_store_empty() {
    let harness = Harness::accepting();
    let report = harness
        .broker
        .owner_import(
            ImportFormat::Bitwarden,
            BITWARDEN_PLAIN.as_bytes(),
            "",
            None,
        )
        .expect("owner import");
    assert_eq!(report.imported, 3);
    assert_eq!(report.skipped_duplicates, 0);
    assert_eq!(report.ids.len(), 3);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("delete")));
    for id in report.ids.iter().take(2) {
        let secret = harness
            .broker
            .owner_reveal(id)
            .expect("stored imported item");
        assert!(!secret.as_str().is_empty());
    }
    let denied = Harness::denying();
    assert!(
        denied
            .broker
            .owner_import(
                ImportFormat::Bitwarden,
                BITWARDEN_PLAIN.as_bytes(),
                "",
                None
            )
            .is_err(),
        "presence denial blocks import"
    );
}

#[tokio::test]
async fn import_method_is_owner_only_and_rejects_bad_requests() {
    let harness = Harness::accepting();
    let params = json!({
        "format": "bitwarden",
        "data": BASE64.encode(BITWARDEN_PLAIN.as_bytes()),
        "password": "",
    });
    let envelope = Envelope {
        id: "import-1".to_owned(),
        method: "import".to_owned(),
        params,
    };
    let value = keyferryx_core::service::owner::dispatch_owner(&harness.broker, &envelope)
        .await
        .expect("owner dispatch");
    assert_eq!(value["imported"], 3);
    assert_eq!(value["skipped_duplicates"], 0);
    assert_eq!(value["ids"].as_array().expect("ids").len(), 3);
    assert!(value["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .any(|warning| warning.as_str().is_some_and(|text| text.contains("delete"))));
    let line = serde_json::to_string(&envelope).expect("serialize envelope");
    let agent_reply = keyferryx_core::service::agent::handle_line(
        &harness.broker,
        &mut keyferryx_core::service::Principal::Anonymous,
        &line,
        None,
    )
    .await;
    assert_eq!(
        agent_reply.error.expect("error").code,
        "METHOD_NOT_AVAILABLE"
    );
    let bad = Envelope {
        id: "import-2".to_owned(),
        method: "import".to_owned(),
        params: json!({"format": "unknown", "data": "", "password": ""}),
    };
    let error = keyferryx_core::service::owner::dispatch_owner(&harness.broker, &bad)
        .await
        .expect_err("unknown format");
    assert!(error.to_string().contains("unknown import format"));
}

#[tokio::test]
async fn lease_issue_over_the_owner_socket_fails_closed_without_presence() {
    // Given: a policy that allows the lease, applied with presence, and a presence
    // script that then denies the issuance prompt.
    let presence = Arc::new(ScriptedPresence::new(
        std::iter::once(Ok(PresenceMethod::Scripted))
            .chain(std::iter::repeat_with(|| Err(PresenceError::Denied)).take(8)),
    ));
    let harness = Harness::with_presence(presence);
    let item = keyferryx_core::store::ItemId::new();
    let mut store = harness.broker.store_for_test().expect("store");
    store
        .add(&keyferryx_core::store::Item {
            id: item.clone(),
            kind: ItemKind::Note,
            title: "target".to_owned(),
            username: None,
            secret: SecretString::new("hidden".to_owned()),
            origin: None,
            fields: std::collections::BTreeMap::new(),
            tags: vec!["ssh".to_owned()],
            totp: None,
        })
        .expect("add item");
    drop(store);
    harness
        .broker
        .owner_policy_apply(
            r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "ssh" }
action = "allow"
ttl = "15m"
max_uses = 2
"#,
        )
        .expect("policy allows ssh");
    let envelope = Envelope {
        id: "lease-denied".to_owned(),
        method: "lease.issue".to_owned(),
        params: json!({
            "item": item.to_string(),
            "principal": "agent:remote:forged",
            "purpose": {"kind": "ssh_askpass", "host": "git.example.test"},
            "ttl_seconds": 900,
            "max_uses": 3,
        }),
    };
    // When: the socket method is called with no successful presence check.
    let error = keyferryx_core::service::owner::dispatch_owner(&harness.broker, &envelope)
        .await
        .expect_err("presence denial must block socket issuance");
    // Then: it fails closed and mints nothing.
    assert!(matches!(
        error,
        keyferryx_core::service::BrokerError::Presence(_)
    ));
    let tail = harness.broker.owner_audit_tail(16).expect("audit tail");
    assert!(
        tail.iter().all(|line| !line.contains("lease_issued")),
        "a denied presence must never record an issuance"
    );
}

#[tokio::test]
async fn lease_issue_over_the_owner_socket_ignores_a_caller_supplied_approver() {
    // Given: an accepting presence and a client that tries to name its own approver.
    let harness = Harness::accepting();
    let item = keyferryx_core::store::ItemId::new();
    let mut store = harness.broker.store_for_test().expect("store");
    store
        .add(&keyferryx_core::store::Item {
            id: item.clone(),
            kind: ItemKind::Note,
            title: "target".to_owned(),
            username: None,
            secret: SecretString::new("hidden".to_owned()),
            origin: None,
            fields: std::collections::BTreeMap::new(),
            tags: vec!["ssh".to_owned()],
            totp: None,
        })
        .expect("add item");
    drop(store);
    harness
        .broker
        .owner_policy_apply(
            r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "ssh" }
action = "allow"
ttl = "15m"
max_uses = 2
"#,
        )
        .expect("policy allows ssh");
    let envelope = Envelope {
        id: "lease-forged-approver".to_owned(),
        method: "lease.issue".to_owned(),
        params: json!({
            "item": item.to_string(),
            "principal": "agent:remote:forged",
            "purpose": {"kind": "ssh_askpass", "host": "git.example.test"},
            "ttl_seconds": 900,
            "max_uses": 3,
            "approver": "local_authentication",
        }),
    };
    // When
    let value = keyferryx_core::service::owner::dispatch_owner(&harness.broker, &envelope)
        .await
        .expect("issuance succeeds");
    // Then: the audit row names the method the broker observed, not the forged one.
    let tail = harness.broker.owner_audit_tail(16).expect("audit tail");
    let issued = tail
        .iter()
        .find(|line| line.contains("lease_issued"))
        .expect("a lease_issued row exists");
    assert!(issued.contains("\"scripted\""));
    assert!(!issued.contains("local_authentication"));
    assert!(value["lease_id"].as_str().is_some());
}
