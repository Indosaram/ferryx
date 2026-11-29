use keyferryx_core::{
    identity::{load_for_broker, DeviceId, Identity, MemoryStore},
    policy::{Policy, PolicyPurposeKind, PolicyRequest},
    store::Store,
};
use rusqlite::Connection;

pub(crate) const DEFAULT_TTL_SECS: u64 = 3600;
pub(crate) const DEFAULT_MAX_USES: u32 = 10;

pub(crate) const POLICY: &str = r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "exec" }
action = "allow"
ttl = "15m"
max_uses = 4
"#;

pub(crate) const DENY_ALL: &str = r#"
[[rule]]
match = { principal = "*", machine = "*", item = "*", purpose = "*" }
action = "deny"
"#;

pub(crate) fn identity() -> Identity {
    load_for_broker(&MemoryStore::default(), DeviceId::new())
        .expect("ephemeral memory identity store succeeds")
}

pub(crate) fn policy(toml: &str) -> Policy {
    Policy::from_toml(toml).expect("fixture TOML is valid")
}

pub(crate) fn request(item_id: uuid::Uuid, purpose: PolicyPurposeKind) -> PolicyRequest {
    request_with(
        "ferryx:ws1:session",
        "host-1",
        item_id,
        &["github"],
        purpose,
        false,
    )
}

pub(crate) fn request_with(
    principal: &str,
    machine: &str,
    item_id: uuid::Uuid,
    tags: &[&str],
    purpose: PolicyPurposeKind,
    interpreter: bool,
) -> PolicyRequest {
    PolicyRequest {
        principal: principal.into(),
        machine: machine.into(),
        item_id,
        item_tags: tags.iter().map(|tag| (*tag).into()).collect(),
        purpose_kind: purpose,
        is_interpreter_exec: interpreter,
    }
}

pub(crate) fn open_store<'a>(home: &std::path::Path, identity: &'a Identity) -> Store<'a> {
    let recipient = identity.recipient();
    Store::open(home, identity, &[recipient]).expect("temp SQLite store opens")
}

/// Isolated `vault.db` home per test; the pid plus a UUID keeps concurrent
/// checkouts and worktrees from colliding on one path.
pub(crate) fn temp_home(label: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!(
        "kfx-policy-{}-{}-{}",
        label,
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&home).expect("temp home directory");
    home
}

pub(crate) fn stored_policy_bytes(store: &Store<'_>) -> Vec<u8> {
    store
        .get_meta("policy")
        .expect("metadata read succeeds")
        .expect("signed policy is present")
}

pub(crate) fn stored_envelope(store: &Store<'_>) -> serde_json::Value {
    serde_json::from_slice(&stored_policy_bytes(store)).expect("envelope is JSON")
}

/// Writes metadata straight into SQLite, bypassing every signature check, so a
/// test can stand in for an attacker with write access to the database file.
pub(crate) fn write_meta(home: &std::path::Path, key: &str, bytes: &[u8]) {
    let connection = Connection::open(home.join("vault.db")).expect("open test database");
    connection
        .execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, bytes],
        )
        .expect("write test metadata");
}

pub(crate) fn set_stored_policy_bytes(home: &std::path::Path, bytes: &[u8]) {
    write_meta(home, "policy", bytes);
}

/// Re-signs an envelope body the way a legitimate writer would, so a test can
/// prove the preimage binding instead of merely "the bytes differ".
pub(crate) fn resign(identity: &Identity, revision: u64, version: u32, toml: &str) -> String {
    let mut preimage = b"keyferryx-policy-v1\0".to_vec();
    preimage.extend_from_slice(&version.to_be_bytes());
    preimage.extend_from_slice(&revision.to_be_bytes());
    preimage.extend_from_slice(toml.as_bytes());
    identity.sign(&preimage).to_string()
}
