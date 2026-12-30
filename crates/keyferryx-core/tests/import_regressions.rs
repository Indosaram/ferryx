//! Regression tests for the owner import contract and KDBX keyfile support.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::identity::{DeviceId, FileStore, MemoryStore};
use keyferryx_core::import::{kdbx, parse_import, ImportFormat, ImportReport};
use keyferryx_core::presence::{PresenceMethod, ScriptedPresence};
use keyferryx_core::service::owner::dispatch_owner;
use keyferryx_core::service::{Broker, BrokerConfig, Envelope, Principal};
use keyferryx_core::store::SecretString;
use serde_json::json;

const BITWARDEN_PLAIN: &str = include_str!("fixtures/bitwarden_plain.json");
const KDBX_PASSWORD: &str = "kfx-kdbx-password";

struct Harness {
    home: PathBuf,
    broker: Arc<Broker>,
}

impl Harness {
    fn accepting() -> Self {
        let home = std::env::temp_dir().join(format!("kfx-import-reg-{}", uuid::Uuid::new_v4()));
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
        let broker = Broker::start(
            config,
            Arc::new(ScriptedPresence::new(
                std::iter::repeat_with(|| Ok(PresenceMethod::Scripted)).take(32),
            )),
        )
        .expect("broker start");
        Self { home, broker }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn assert_report_contract(report: &ImportReport) {
    assert!(report.warnings.iter().any(
        |warning| warning.contains("delete") && warning.to_ascii_lowercase().contains("export")
    ));
}

#[tokio::test]
async fn owner_import_second_export_is_fully_deduplicated() {
    let harness = Harness::accepting();
    let first = harness
        .broker
        .owner_import(
            ImportFormat::Bitwarden,
            BITWARDEN_PLAIN.as_bytes(),
            "",
            None,
        )
        .expect("first import");
    assert_eq!(first.imported, 3);
    assert_eq!(first.skipped_duplicates, 0);
    assert_report_contract(&first);
    let second = harness
        .broker
        .owner_import(
            ImportFormat::Bitwarden,
            BITWARDEN_PLAIN.as_bytes(),
            "",
            None,
        )
        .expect("second import");
    assert_eq!(second.imported, 0);
    assert_eq!(second.skipped_duplicates, 3);
    assert!(second.ids.is_empty());
    assert_report_contract(&second);
    let store = harness.broker.store_for_test().expect("store");
    assert_eq!(store.list().expect("list items").len(), 3);
}

#[tokio::test]
async fn owner_import_dedupes_within_one_batch() {
    let harness = Harness::accepting();
    let doubled = BITWARDEN_PLAIN.replace(
        "\"items\": [",
        "\"items\": [{\"name\":\"GitHub\",\"type\":1,\"login\":{\"username\":\"octo\",\"password\":\"gh-pw-1\",\"uris\":[{\"uri\":\"https://github.com\"}]}},",
    );
    let report = harness
        .broker
        .owner_import(ImportFormat::Bitwarden, doubled.as_bytes(), "", None)
        .expect("import doubled batch");
    assert_eq!(report.imported, 3);
    assert_eq!(report.skipped_duplicates, 1);
    let store = harness.broker.store_for_test().expect("store");
    assert_eq!(store.list().expect("list items").len(), 3);
}

#[tokio::test]
async fn owner_import_deletion_makes_the_record_importable_again() {
    let harness = Harness::accepting();
    let first = harness
        .broker
        .owner_import(
            ImportFormat::Bitwarden,
            BITWARDEN_PLAIN.as_bytes(),
            "",
            None,
        )
        .expect("first import");
    let id = first.ids.first().expect("imported id").clone();
    harness.broker.owner_item_delete(&id).expect("delete item");
    let second = harness
        .broker
        .owner_import(
            ImportFormat::Bitwarden,
            BITWARDEN_PLAIN.as_bytes(),
            "",
            None,
        )
        .expect("second import");
    assert_eq!(second.imported, 1);
    assert_eq!(second.skipped_duplicates, 2);
}

#[tokio::test]
async fn owner_dispatch_returns_full_import_report() {
    let harness = Harness::accepting();
    let envelope = Envelope {
        id: "import-report-1".to_owned(),
        method: "import".to_owned(),
        params: json!({
            "format": "bitwarden",
            "data": BASE64.encode(BITWARDEN_PLAIN.as_bytes()),
            "password": "",
        }),
    };
    let value = dispatch_owner(&harness.broker, &envelope)
        .await
        .expect("owner dispatch");
    assert_eq!(value["imported"], 3);
    assert_eq!(value["skipped_duplicates"], 0);
    assert_eq!(value["ids"].as_array().expect("ids").len(), 3);
    let warnings = value["warnings"].as_array().expect("warnings");
    assert!(warnings
        .iter()
        .any(|warning| warning.as_str().is_some_and(
            |text| text.contains("delete") && text.to_ascii_lowercase().contains("export")
        )));
    let agent_reply = keyferryx_core::service::agent::handle_line(
        &harness.broker,
        &mut Principal::Anonymous,
        &serde_json::to_string(&envelope).expect("serialize envelope"),
        None,
    )
    .await;
    assert_eq!(
        agent_reply.error.expect("error").code,
        "METHOD_NOT_AVAILABLE"
    );
}

#[test]
fn kdbx_password_and_keyfile_opening_is_exact() {
    let keyfile = b"keyferryx-kdbx-regression-key";
    let entries = vec![(
        "Keyfile entry".to_owned(),
        "key-user".to_owned(),
        "key-secret".to_owned(),
        "Work".to_owned(),
    )];
    let bytes = kdbx::build_kdbx_fixture(&entries, Some(keyfile)).expect("build keyfile KDBX");
    let items = parse_import(ImportFormat::Kdbx, &bytes, KDBX_PASSWORD, Some(keyfile))
        .expect("password and keyfile open");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].item.title, "Keyfile entry");
    assert_secret(
        items[0].item.username.as_ref().expect("username"),
        "key-user",
    );
    assert!(parse_import(ImportFormat::Kdbx, &bytes, KDBX_PASSWORD, None).is_err());
    assert!(parse_import(
        ImportFormat::Kdbx,
        &bytes,
        KDBX_PASSWORD,
        Some(b"wrong keyfile bytes"),
    )
    .is_err());
    assert_eq!(
        parse_import(ImportFormat::Kdbx, &bytes, KDBX_PASSWORD, Some(keyfile))
            .expect("reopen")
            .len(),
        1
    );
}

#[tokio::test]
async fn failed_keyfile_import_leaves_store_unchanged() {
    let harness = Harness::accepting();
    let keyfile = b"keyferryx-kdbx-store-key";
    let entries = vec![(
        "Stored entry".to_owned(),
        "stored-user".to_owned(),
        "stored-secret".to_owned(),
        "Work".to_owned(),
    )];
    let bytes = kdbx::build_kdbx_fixture(&entries, Some(keyfile)).expect("build keyfile KDBX");
    assert!(
        harness
            .broker
            .owner_import(ImportFormat::Kdbx, &bytes, KDBX_PASSWORD, None)
            .is_err(),
        "missing keyfile must be rejected"
    );
    assert!(harness
        .broker
        .store_for_test()
        .expect("store")
        .list()
        .expect("list")
        .is_empty());
    assert!(
        harness
            .broker
            .owner_import(
                ImportFormat::Kdbx,
                &bytes,
                KDBX_PASSWORD,
                Some(b"wrong keyfile bytes"),
            )
            .is_err(),
        "wrong keyfile must be rejected"
    );
    assert!(harness
        .broker
        .store_for_test()
        .expect("store")
        .list()
        .expect("list")
        .is_empty());
    let report = harness
        .broker
        .owner_import(ImportFormat::Kdbx, &bytes, KDBX_PASSWORD, Some(keyfile))
        .expect("correct keyfile import");
    assert_eq!(report.imported, 1);
    let store = harness.broker.store_for_test().expect("store");
    assert_eq!(store.list().expect("list").len(), 1);
}

#[tokio::test]
async fn owner_dispatch_accepts_base64_keyfile() {
    let harness = Harness::accepting();
    let keyfile = b"keyferryx-kdbx-dispatch-key";
    let entries = vec![(
        "Dispatch entry".to_owned(),
        "dispatch-user".to_owned(),
        "dispatch-secret".to_owned(),
        "Work".to_owned(),
    )];
    let bytes = kdbx::build_kdbx_fixture(&entries, Some(keyfile)).expect("build keyfile KDBX");
    let envelope = Envelope {
        id: "import-keyfile-1".to_owned(),
        method: "import".to_owned(),
        params: json!({
            "format": "kdbx",
            "data": BASE64.encode(&bytes),
            "password": KDBX_PASSWORD,
            "keyfile_b64": BASE64.encode(keyfile),
        }),
    };
    let value = dispatch_owner(&harness.broker, &envelope)
        .await
        .expect("owner dispatch with keyfile");
    assert_eq!(value["imported"], 1);
    assert_eq!(value["ids"].as_array().expect("ids").len(), 1);
}

fn assert_secret(value: &SecretString, expected: &str) {
    assert_eq!(value.expose_secret(), expected);
}
