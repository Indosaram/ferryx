//! Provider-scoped cloud secrets in the vault, with a legacy OS-keyring fallback.
//!
//! The vault item for a provider is `ferryx-cloud:<provider>` with tags
//! `["cloud-provider", <provider>]`. Reads happen inside the broker process as
//! the internal principal and never travel through an agent socket. The legacy
//! keyring entry (`ferryx.cloud.provider.<provider>`) is a fallback only:
//! migration copies values into the vault, and only an explicit `--cleanup`
//! deletes legacy entries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keyferryx_core::identity::Identity;
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{device_id, identity_store, Broker};
use keyferryx_core::store::{ItemKind, ItemSummary, Store};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cloud_host::secrets::ALLOWED_KEYS;

/// Internal-only reader identity. Never used by an agent session or a remote client.
pub const INTERNAL_CLOUD_PRINCIPAL: &str = "ferryx:internal:cloud_host";
/// Tag set on every provider item.
pub const CLOUD_PROVIDER_TAG: &str = "cloud-provider";
/// Prefix of every provider item title.
pub const ITEM_TITLE_PREFIX: &str = "ferryx-cloud:";
/// Service name of the legacy OS keyring entries.
pub const LEGACY_KEYRING_SERVICE: &str = "ferryx.cloud.provider";

/// Signed policy rule for the daemon: only the internal principal may read the
/// `cloud-provider` tag. Agent principals have a different prefix.
pub const INTERNAL_CLOUD_POLICY: &str = r#"
[[rule]]
[rule.match]
principal = "ferryx:internal:cloud_host"
machine = "*"
item = "tag:cloud-provider"
purpose = "*"
action = "allow"
"#;

/// Counts only. Secret values never enter this report or the IPC response.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudMigrationReport {
    pub migrated: usize,
    pub skipped: usize,
    pub cleaned_up: usize,
}

/// Failures surfaced by an owner-triggered migration.
#[derive(Debug, Error)]
pub enum CloudSecretsError {
    #[error("failed to read cloud secrets file: {0}")]
    Read(String),
    #[error("failed to inspect vault items: {0}")]
    Inspect(String),
    #[error("failed to add item to vault: {0}")]
    Add(String),
    #[error("failed to clean up a legacy keyring entry: {0}")]
    Cleanup(String),
}

/// Read/write seam for legacy provider secrets in the OS keyring.
pub trait KeyringBackend: Send + Sync {
    fn get(&self, provider: &str) -> Option<String>;
    fn delete(&self, provider: &str) -> Result<(), String>;
}

impl<T> KeyringBackend for T
where
    T: Fn(&str) -> Option<String> + Send + Sync,
{
    fn get(&self, provider: &str) -> Option<String> {
        self(provider)
    }

    fn delete(&self, _provider: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Read-only legacy access; there is no deletion method on this path.
pub struct LegacyReader {
    backend: Arc<dyn KeyringBackend>,
}

impl LegacyReader {
    /// Wraps the platform keyring behind a read-only facade.
    pub fn new(backend: Arc<dyn KeyringBackend>) -> Self {
        Self { backend }
    }
}

impl CloudSecretLookup for LegacyReader {
    fn secret(&mut self, key: &str) -> Option<String> {
        let provider = provider_for_key(key)?;
        let raw = self.backend.get(provider)?;
        let prefix = format!("{key}=");
        raw.lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
    }
}

/// Reads one key through the installed broker lookup, falling back to the legacy keyring
/// only when the vault has no provider item or no broker is installed. This path cannot delete.
pub fn injected_secret(key: &str) -> Option<String> {
    let legacy = LegacyReader::new(Arc::new(legacy_keyring()));
    lookup::resolve(key, &legacy)
}

/// Env fixture selected by the daemon owner, never by an IPC client.
pub fn secrets_file_path() -> Option<PathBuf> {
    crate::cloud_host::secrets::secrets_file_path()
}

/// Provider that owns one allowed environment key.
pub fn provider_for_key(key: &str) -> Option<&'static str> {
    match key {
        "DAYTONA_API_KEY" | "FERRYX_CODESPACE_REPO" | "FERRYX_CODESPACE_MACHINE" => {
            Some(match key {
                "DAYTONA_API_KEY" => "daytona",
                _ => "codespaces",
            })
        }
        "E2B_API_KEY" => Some("e2b"),
        "FREESTYLE_API_KEY" => Some("freestyle"),
        "BL_API_KEY" | "BL_WORKSPACE" => Some("blaxel"),
        _ => None,
    }
}

fn is_allowed_key(key: &str) -> bool {
    ALLOWED_KEYS.contains(&key)
}

fn item_title(provider: &str) -> String {
    format!("{ITEM_TITLE_PREFIX}{provider}")
}

pub fn legacy_account(provider: &str) -> String {
    format!("{LEGACY_KEYRING_SERVICE}.{provider}")
}

/// Migrates provider secrets from the plaintext env file into provider items.
///
/// Vault-present providers are skipped. The env file is never rewritten or
/// deleted; legacy keyring entries are deleted only when `cleanup` is true.
pub fn migrate_env_file(
    broker: &Broker,
    env_path: &Path,
    cleanup: bool,
) -> Result<CloudMigrationReport, CloudSecretsError> {
    migrate_env_file_with(broker, env_path, cleanup, &legacy_keyring())
}

/// Injectable migration core; the keyring is the only external side effect.
pub fn migrate_env_file_with<K: KeyringBackend + ?Sized>(
    broker: &Broker,
    env_path: &Path,
    cleanup: bool,
    keyring: &K,
) -> Result<CloudMigrationReport, CloudSecretsError> {
    let bytes =
        std::fs::read(env_path).map_err(|error| CloudSecretsError::Read(error.to_string()))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|error| CloudSecretsError::Read(error.to_string()))?;
    let parsed = crate::cloud_host::secrets::parse_env_map(text);
    let present = present_providers(broker).map_err(CloudSecretsError::Inspect)?;

    let mut providers: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for key in ALLOWED_KEYS {
        let Some(value) = parsed.get(*key) else { continue };
        let Some(provider) = provider_for_key(key) else { continue };
        providers.entry(provider).or_default().push((key, value));
    }

    let mut report = CloudMigrationReport::default();
    for (provider, values) in providers {
        if present.iter().any(|existing| existing == provider) {
            report.skipped += 1;
        } else {
            let secret = values
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("\n");
            broker
                .owner_item_add(&ItemInput {
                    id: None,
                    kind: ItemKind::ApiKey,
                    title: item_title(provider),
                    username: None,
                    secret,
                    origin: None,
                    tags: vec![CLOUD_PROVIDER_TAG.to_owned(), provider.to_owned()],
                })
                .map_err(|error| CloudSecretsError::Add(error.to_string()))?;
            report.migrated += 1;
        }
        if cleanup && keyring.get(provider).is_some() {
            keyring
                .delete(provider)
                .map_err(CloudSecretsError::Cleanup)?;
            report.cleaned_up += 1;
        }
    }
    Ok(report)
}

/// Reads one provider item from the open store as the internal principal.
pub fn load_provider_secret(store: &Store<'_>, provider: &str, key: &str) -> Option<String> {
    if !is_allowed_key(key) || provider_for_key(key) != Some(provider) {
        return None;
    }
    let entry = store
        .list()
        .ok()?
        .into_iter()
        .find(|entry| entry.title == item_title(provider))?;
    let item = store.get(&entry.id).ok()?.item;
    if !item.tags.iter().any(|tag| tag == CLOUD_PROVIDER_TAG) {
        return None;
    }
    let prefix = format!("{key}=");
    item.secret
        .expose_secret()
        .lines()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
}

/// Loads one provider key from an already-open store.
pub fn load_key_from_store(store: &Store<'_>, key: &str) -> Option<String> {
    load_provider_secret(store, provider_for_key(key)?, key)
}

/// Broker-scoped encrypted store opened as the internal principal.
pub struct VaultStore {
    identity: Identity,
    home: std::path::PathBuf,
}

impl VaultStore {
    /// Opens the store without touching secrets in logs or reports.
    pub fn open(broker: &Broker) -> Result<Self, String> {
        let home = broker.home();
        let identity_store = identity_store(home).map_err(|error| error.to_string())?;
        let device = device_id(home).map_err(|error| error.to_string())?;
        let identity = keyferryx_core::identity::load_for_broker(identity_store.as_ref(), device)
            .map_err(|error| error.to_string())?;
        Ok(Self { identity, home: home.to_path_buf() })
    }

    /// Borrows the open store for one read.
    pub fn with_store<T>(&self, read: impl FnOnce(&Store<'_>) -> T) -> Result<T, String> {
        let store =
            Store::open(&self.home, &self.identity, &[self.identity.recipient()])
                .map_err(|error| error.to_string())?;
        Ok(read(&store))
    }
}

/// Provider titles already in the vault, without reading any secret.
fn present_providers(broker: &Broker) -> Result<Vec<String>, String> {
    VaultStore::open(broker)?.with_store(|store| {
        store
            .list()
            .map(|entries: Vec<ItemSummary>| {
                entries
                    .into_iter()
                    .filter(|entry| entry.tags.iter().any(|tag| tag == CLOUD_PROVIDER_TAG))
                    .map(|entry| {
                        entry
                            .title
                            .strip_prefix(ITEM_TITLE_PREFIX)
                            .unwrap_or(&entry.title)
                            .to_owned()
                    })
                    .collect()
            })
            .map_err(|error| error.to_string())
    })?
}

struct VaultReader {
    broker: Arc<Broker>,
}

impl CloudSecretLookup for VaultReader {
    fn secret(&mut self, key: &str) -> Option<String> {
        let handle = VaultStore::open(&self.broker).ok()?;
        handle.with_store(|store| load_key_from_store(store, key)).ok().flatten()
    }
}

/// Install the in-process vault reader for cloud-host key loading.
#[cfg(not(test))]
pub fn install_default_lookup(broker: Arc<Broker>) {
    lookup::install(Arc::new(VaultReader { broker }));
}

pub use lookup::CloudSecretLookup;

mod lookup;

#[cfg(test)]
mod tests;

#[cfg(not(test))]
mod keyring_backend;

#[cfg(not(test))]
fn legacy_keyring() -> impl KeyringBackend {
    keyring_backend::OsKeyring
}

#[cfg(test)]
fn legacy_keyring() -> NeverKeyring {
    NeverKeyring
}

#[cfg(test)]
struct NeverKeyring;

#[cfg(test)]
impl KeyringBackend for NeverKeyring {
    fn get(&self, _provider: &str) -> Option<String> {
        None
    }

    fn delete(&self, _provider: &str) -> Result<(), String> {
        Ok(())
    }
}
