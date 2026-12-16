//! Cloud provider secrets in the vault, with the plaintext env file as the legacy source.
//!
//! Items are `api_key` records titled `ferryx-cloud:<provider>` and tagged
//! `["cloud-host", <provider>]`. One item holds every `KEY=VALUE` line that provider owns, so
//! `BL_API_KEY` and `BL_WORKSPACE` travel together and a later import can add a key the first
//! import did not have.
//!
//! Three callers read this module and each gets the narrowest surface it needs:
//!
//! - migration runs as an owner operation, so every item write goes through
//!   [`keyferryx_core::service::Broker::owner_item_add`] and its broker-side presence check;
//! - a read that needs values decrypts as the internal principal named by
//!   [`INTERNAL_CLOUD_PRINCIPAL`]: [`reveal_with_presence`] asks for OS presence once, then
//!   evaluates [`INTERNAL_CLOUD_RULE`] against every tagged item and decrypts only the items the
//!   policy answers `Allow` for (tag `cloud-host`). An item no rule allows is skipped, never
//!   decrypted, so the signed rule is the gate and presence is the human confirmation behind it.
//!   The daemon parks the result in [`cache`] for the synchronous
//!   [`crate::cloud_host::secrets::load_var`] path;
//! - a read that needs only "is this provider configured" goes through
//!   [`crate::cloud_host::secrets::provider_statuses_with`] against an already revealed map, so it
//!   never decrypts anything itself.
//!
//! The env file is never rewritten or deleted here. Only an explicit `--cleanup` removes the
//! legacy OS-keyring entry, and only on macOS where that entry can exist at all.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use keyferryx_core::identity::Identity;
use keyferryx_core::presence::Presence;
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::service::owner::ItemInput;
use keyferryx_core::service::{device_id, identity_store, Broker};
use keyferryx_core::store::{ItemKind, ItemSummary};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cloud_host::secrets::ALLOWED_KEYS;
use crate::vault::device_sync::open_authorized_store;

/// Principal the vault policy names for cloud-host reads. No agent session is ever minted with
/// this identity; it documents the boundary the policy rule below encodes.
pub const INTERNAL_CLOUD_PRINCIPAL: &str = "ferryx:internal:cloud_host";
/// Tag on every provider item. Matches the plan's `cloud-host` tag.
pub const CLOUD_PROVIDER_TAG: &str = "cloud-host";
/// Prefix of every provider item title.
pub const ITEM_TITLE_PREFIX: &str = "ferryx-cloud:";
/// Service name of the legacy OS keyring entries.
pub const LEGACY_KEYRING_SERVICE: &str = "ferryx.cloud.provider";
/// Wire code the owner dispatch answers when no vault item holds a provider's keys yet.
///
/// The desktop write path keys its fallback on this code alone: only that answer means the file
/// is still the live location. Any other error is reported rather than silently written to a
/// file nothing reads.
pub const NO_VAULT_ITEM_CODE: &str = "NO_VAULT_ITEM";

/// Signed policy rule for the internal principal.
///
/// This is the document the owner applies, not a whole policy: see
/// [`merge_internal_rule`], which appends it to whatever the owner already has instead of
/// replacing the file.
///
/// `action` sits above `[rule.match]`: TOML assigns every key after a table header to that table,
/// so an `action` written below it would be read as a match field and the whole policy refused.
pub const INTERNAL_CLOUD_RULE: &str = r#"
[[rule]]
action = "allow"
[rule.match]
principal = "ferryx:internal:cloud_host"
machine = "*"
item = "tag:cloud-host"
purpose = "*"
"#;

/// Counts only. No secret value enters this report or the IPC response that carries it.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudMigrationReport {
    /// Providers whose keys were written into the vault.
    pub migrated: usize,
    /// Providers skipped because an item for them already exists.
    pub skipped: usize,
    /// Legacy keyring entries removed by `--cleanup`.
    pub cleaned_up: usize,
}

/// Failures surfaced by a migration or a reveal.
#[derive(Debug, Error)]
pub enum CloudSecretsError {
    #[error("cannot read the cloud secrets file: {0}")]
    Read(String),
    #[error("cannot inspect vault items: {0}")]
    Inspect(String),
    #[error("cannot add a vault item: {0}")]
    Add(String),
    #[error("cannot remove a legacy keyring entry: {0}")]
    Cleanup(String),
    #[error("the vault needs the desktop keychain: {0}")]
    Identity(String),
    #[error("user presence was not confirmed")]
    PresenceDenied,
    #[error("the stored policy is damaged and will not be modified")]
    PolicyDamaged,
    #[error("cannot merge the internal cloud rule into the policy: {0}")]
    PolicyMerge(String),
}

/// Read/write seam for the legacy provider secrets in the OS keyring.
///
/// Migration is the only writer-side caller, and only `--cleanup` deletes.
pub trait KeyringBackend: Send + Sync {
    /// Returns the legacy `KEY=VALUE` payload for one provider, when an entry exists.
    fn get(&self, provider: &str) -> Option<String>;
    /// Removes one legacy entry.
    ///
    /// # Errors
    /// Returns a platform or credential-store failure message.
    fn delete(&self, provider: &str) -> Result<(), String>;
}

/// The provider that owns one allowed environment key.
#[must_use]
pub fn provider_for_key(key: &str) -> Option<&'static str> {
    match key {
        "DAYTONA_API_KEY" => Some("daytona"),
        "DAYTONA_ALT_API_KEY" => Some("daytona-alt"),
        "E2B_API_KEY" => Some("e2b"),
        "FREESTYLE_API_KEY" => Some("freestyle"),
        "BL_API_KEY" | "BL_WORKSPACE" => Some("blaxel"),
        "FERRYX_CODESPACE_REPO" | "FERRYX_CODESPACE_MACHINE" => Some("codespaces"),
        _ => None,
    }
}

/// Title of the provider item that holds `provider`'s keys.
#[must_use]
pub fn item_title(provider: &str) -> String {
    format!("{ITEM_TITLE_PREFIX}{provider}")
}

/// Keyring account name for one provider's legacy entry.
#[must_use]
pub fn legacy_account(provider: &str) -> String {
    format!("{LEGACY_KEYRING_SERVICE}.{provider}")
}

/// Whether an item's tags mark it as a cloud provider item. Takes the tags rather than a summary
/// because the store and the broker's owner surface each project items into their own summary
/// type.
fn is_cloud_item(tags: &[String]) -> bool {
    tags.iter().any(|tag| tag == CLOUD_PROVIDER_TAG)
}

/// The policy text currently installed, or an empty string when none is.
///
/// `owner_policy_show` returns the stored meta row, which is a signed JSON envelope whose `toml`
/// field holds the document. Reading the envelope as TOML would fail, so it is unwrapped here.
///
/// # Errors
/// Returns [`CloudSecretsError::Inspect`] when the store cannot be read, and
/// [`CloudSecretsError::PolicyDamaged`] when the broker reported an integrity event: a damaged
/// policy is never merged into or overwritten.
pub fn installed_policy_toml(broker: &Broker) -> Result<String, CloudSecretsError> {
    let shown = broker
        .owner_policy_show()
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    if shown.get("integrity").is_some_and(|value| !value.is_null()) {
        return Err(CloudSecretsError::PolicyDamaged);
    }
    let raw = shown
        .get("toml")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    let envelope: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| CloudSecretsError::PolicyDamaged)?;
    Ok(envelope
        .get("toml")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned())
}

/// Appends the internal cloud rule to an existing policy document.
///
/// Returns the input unchanged when the rule is already present, so repeated migrations never
/// grow the file. Every other rule is preserved: the cloud rule is appended, never substituted.
/// The merged document is validated before it is returned, so a policy that would not parse is
/// refused here instead of replacing a working one.
///
/// # Errors
/// Returns [`CloudSecretsError::PolicyMerge`] when the existing text or the merged result does
/// not parse.
pub fn merge_internal_rule(existing: &str) -> Result<String, CloudSecretsError> {
    let current = keyferryx_core::policy::Policy::from_toml(existing)
        .map_err(|error| CloudSecretsError::PolicyMerge(error.to_string()))?;
    let rule_policy = keyferryx_core::policy::Policy::from_toml(INTERNAL_CLOUD_RULE)
        .map_err(|error| CloudSecretsError::PolicyMerge(error.to_string()))?;
    let wanted = rule_policy
        .rules()
        .first()
        .ok_or_else(|| CloudSecretsError::PolicyMerge("the internal rule is empty".to_owned()))?;
    if current.rules().iter().any(|rule| rule == wanted) {
        return Ok(existing.to_owned());
    }
    let mut merged = existing.trim_end().to_owned();
    if !merged.is_empty() {
        merged.push('\n');
    }
    merged.push_str(INTERNAL_CLOUD_RULE.trim_start());
    merged.push('\n');
    keyferryx_core::policy::Policy::from_toml(&merged)
        .map_err(|error| CloudSecretsError::PolicyMerge(error.to_string()))?;
    Ok(merged)
}

/// Installs the internal cloud rule next to whatever policy the owner already has.
///
/// Applying a policy is a presence-gated owner operation of its own, so this is called once per
/// migration and only when the rule is genuinely missing.
///
/// # Errors
/// Returns a read, merge, or apply failure.
pub fn ensure_internal_rule(broker: &Broker) -> Result<(), CloudSecretsError> {
    let existing = installed_policy_toml(broker)?;
    let merged = merge_internal_rule(&existing)?;
    if merged == existing {
        return Ok(());
    }
    broker
        .owner_policy_apply(&merged)
        .map_err(|error| CloudSecretsError::Add(error.to_string()))
}

/// Splits one provider item's stored payload into the keys it carries.
///
/// The payload is the `KEY=VALUE` line set the migration wrote, so a later import can append the
/// keys a first import did not have without disturbing the rest.
#[must_use]
pub fn parse_item_payload(payload: &str) -> BTreeMap<String, String> {
    crate::cloud_host::secrets::parse_env_map(payload)
}

/// Renders the payload for one provider from the keys it owns.
fn render_payload(values: &[(&str, &str)]) -> String {
    values
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Migrates the plaintext env file into provider items.
///
/// A provider already in the vault is not skipped outright: any key it is missing is appended to
/// its existing item, so `BL_API_KEY` imported on one run and `BL_WORKSPACE` on the next both end
/// up in one item. The env file is left in place.
///
/// # Errors
/// Returns a read, store, or item-write failure.
pub fn migrate_env_file(
    broker: &Broker,
    env_path: &Path,
    cleanup: bool,
    keyring: &dyn KeyringBackend,
) -> Result<CloudMigrationReport, CloudSecretsError> {
    let text = std::fs::read_to_string(env_path)
        .map_err(|error| CloudSecretsError::Read(error.to_string()))?;
    let parsed = crate::cloud_host::secrets::parse_env_map(&text);

    let mut wanted: BTreeMap<&'static str, Vec<(&'static str, &str)>> = BTreeMap::new();
    for key in ALLOWED_KEYS {
        let Some(value) = parsed.get(*key) else {
            continue;
        };
        let Some(provider) = provider_for_key(key) else {
            continue;
        };
        wanted
            .entry(provider)
            .or_default()
            .push((key, value.as_str()));
    }

    let existing = broker
        .owner_items_list()
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    let mut report = CloudMigrationReport::default();

    for (provider, values) in wanted {
        let title = item_title(provider);
        match existing
            .iter()
            .find(|entry| entry.title == title && is_cloud_item(&entry.tags))
        {
            None => {
                broker
                    .owner_item_add(&ItemInput {
                        id: None,
                        kind: ItemKind::ApiKey,
                        title,
                        username: None,
                        secret: render_payload(&values),
                        origin: None,
                        tags: vec![CLOUD_PROVIDER_TAG.to_owned(), provider.to_owned()],
                    })
                    .map_err(|error| CloudSecretsError::Add(error.to_string()))?;
                report.migrated += 1;
            }
            Some(summary) => {
                // The stored payload is what decides which keys are missing; reading it is an
                // owner operation and costs one presence confirmation.
                let current = broker
                    .owner_reveal(&summary.id)
                    .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
                let held = parse_item_payload(current.as_str());
                let missing: Vec<(&str, &str)> = values
                    .iter()
                    .copied()
                    .filter(|(key, _)| !held.contains_key(*key))
                    .collect();
                if missing.is_empty() {
                    report.skipped += 1;
                } else {
                    let mut merged: Vec<(&str, String)> = held
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.clone()))
                        .collect();
                    merged.extend(
                        missing
                            .iter()
                            .map(|(key, value)| (*key, (*value).to_owned())),
                    );
                    let payload = merged
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    broker
                        .owner_item_update(&ItemInput {
                            id: Some(summary.id.clone()),
                            kind: ItemKind::ApiKey,
                            title: summary.title.clone(),
                            username: None,
                            secret: payload,
                            origin: None,
                            tags: summary.tags.clone(),
                        })
                        .map_err(|error| CloudSecretsError::Add(error.to_string()))?;
                    report.migrated += 1;
                }
            }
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

/// Parses one stored item id into the UUID the policy engine matches on.
fn policy_item_id(summary: &ItemSummary) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(&summary.id.to_string()).ok()
}

/// The policy a cloud read is evaluated against: the owner's document plus the built-in rule.
///
/// The built-in rule is merged in memory rather than assumed to be installed, so a read can never
/// depend on the owner having applied the rule first, and a document that does not name the
/// internal principal still narrows the result instead of widening it.
///
/// # Errors
/// Returns every [`installed_policy_toml`] and [`merge_internal_rule`] failure.
pub fn internal_authorized_policy(broker: &Broker) -> Result<String, CloudSecretsError> {
    let installed = installed_policy_toml(broker)?;
    merge_internal_rule(&installed)
}

/// Reads every cloud-host item the policy allows the internal principal to read.
///
/// The confirmation happens before the store is opened, because item titles and tags are inside
/// the encrypted payload: merely listing the vault decrypts every row. A denied prompt therefore
/// decrypts nothing at all.
///
/// Authorization is per item, not per call: every tagged item is evaluated as
/// [`INTERNAL_CLOUD_PRINCIPAL`] against `policy_toml`, and only an `Allow` item is decrypted.
/// `Ask` and `Deny` both skip the item, so a policy that does not name the internal principal
/// returns an empty map rather than values. That is what makes [`INTERNAL_CLOUD_RULE`]
/// load-bearing instead of decorative.
///
/// # Errors
/// Returns [`CloudSecretsError::PresenceDenied`] when the user does not confirm,
/// [`CloudSecretsError::PolicyMerge`] when `policy_toml` does not parse, and
/// [`CloudSecretsError::Inspect`] when the store cannot be read.
#[allow(clippy::significant_drop_tightening)]
pub fn reveal_with_presence(
    home: &Path,
    identity: &Identity,
    presence: &dyn Presence,
    policy_toml: &str,
) -> Result<BTreeMap<String, String>, CloudSecretsError> {
    presence
        .confirm(
            "read cloud provider keys from the vault",
            DEFAULT_PRESENCE_TIMEOUT,
        )
        .map_err(|_| CloudSecretsError::PresenceDenied)?;

    let policy = keyferryx_core::policy::Policy::from_toml(policy_toml)
        .map_err(|error| CloudSecretsError::PolicyMerge(error.to_string()))?;
    let engine = keyferryx_core::policy::PolicyEngine::new(&policy);
    let machine = keyferryx_core::service::broker::machine_id();

    let store = open_authorized_store(home, identity)
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    let cloud: Vec<ItemSummary> = store
        .list()
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?
        .into_iter()
        .filter(|summary| is_cloud_item(&summary.tags))
        .collect();

    let mut values = BTreeMap::new();
    for summary in cloud {
        let Some(item_id) = policy_item_id(&summary) else {
            continue;
        };
        let request = keyferryx_core::policy::PolicyRequest {
            principal: INTERNAL_CLOUD_PRINCIPAL.to_owned(),
            machine: machine.clone(),
            item_id,
            item_tags: summary.tags.clone(),
            purpose_kind: keyferryx_core::policy::PolicyPurposeKind::Http,
            is_interpreter_exec: false,
        };
        if !matches!(
            engine.evaluate(&request),
            keyferryx_core::policy::PolicyDecision::Allow { .. }
        ) {
            continue;
        }
        let stored = store
            .get(&summary.id)
            .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
        for (key, value) in parse_item_payload(stored.item.secret.expose_secret()) {
            if ALLOWED_KEYS.contains(&key.as_str()) && provider_for_key(&key).is_some() {
                values.insert(key, value);
            }
        }
    }
    Ok(values)
}

/// Loads this device's identity and the vault home, then reads as the internal principal.
///
/// This is the only value-reading entry in the tree. It runs in the daemon, which is also the
/// process [`crate::cloud_host::secrets::load_var`] resolves in, so the map it just authorized is
/// the map that path reads next.
///
/// # Errors
/// Returns [`CloudSecretsError::Identity`] when the keychain has no vault identity, plus every
/// [`internal_authorized_policy`] and [`reveal_with_presence`] failure.
pub fn reveal_as_internal_principal(
    broker: &Broker,
    presence: &dyn Presence,
) -> Result<BTreeMap<String, String>, CloudSecretsError> {
    let home = crate::vault::vault_home();
    let identity_store =
        identity_store(&home).map_err(|error| CloudSecretsError::Identity(error.to_string()))?;
    let device =
        device_id(&home).map_err(|error| CloudSecretsError::Identity(error.to_string()))?;
    let identity = keyferryx_core::identity::load_for_broker(identity_store.as_ref(), device)
        .map_err(|error| CloudSecretsError::Identity(error.to_string()))?;
    let policy = internal_authorized_policy(broker)?;
    let values = reveal_with_presence(&home, &identity, presence, &policy)?;
    cache_install(values.clone());
    Ok(values)
}

/// The cached map, or one presence-gated [`reveal_as_internal_principal`] when nothing is cached.
///
/// # Errors
/// Returns every [`reveal_as_internal_principal`] failure.
pub fn cached_or_reveal(
    broker: &Broker,
    presence: &dyn Presence,
) -> Result<BTreeMap<String, String>, CloudSecretsError> {
    cached_or_reveal_with(|| reveal_as_internal_principal(broker, presence))
}

/// Runs `reveal` at most once at a time and only while the cache is empty.
///
/// Concurrent callers queue on one gate: the first prompts, the rest wait for it and answer from
/// the map it cached. Without the gate every caller started its own confirmation, and macOS
/// cancels a pending LocalAuthentication evaluation when the next one starts (`LAError` -4), so a
/// burst of key reads cancelled each prompt before the owner could answer any of them.
fn cached_or_reveal_with(
    reveal: impl FnOnce() -> Result<BTreeMap<String, String>, CloudSecretsError>,
) -> Result<BTreeMap<String, String>, CloudSecretsError> {
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _gate = GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(values) = cache_snapshot() {
        return Ok(values);
    }
    reveal()
}

/// Provider statuses for the daemon's status verb.
///
/// Answers from values revealed earlier in this process when there are any, so a repeated status
/// poll does not re-prompt. Only a daemon that has never revealed falls back to one presence
/// confirmation.
///
/// # Errors
/// Returns every [`provider_statuses_from_vault`] failure.
pub fn provider_statuses_cached_or_reveal(
    broker: &Broker,
    presence: &dyn Presence,
) -> Result<Vec<crate::cloud_host::secrets::ProviderStatus>, CloudSecretsError> {
    if cache_is_populated() {
        return Ok(provider_statuses_from_sources());
    }
    provider_statuses_from_vault(broker, presence)
}

/// Provider statuses computed from the vault, revealing values once.
///
/// This is the daemon-side entry the owner dispatch calls for `cloud.provider_status` and after
/// `cloud.migrate_secrets`. It reads with [`cached_or_reveal`], which publishes the map to the
/// cache, so a later synchronous [`crate::cloud_host::secrets::load_var`] in this process answers
/// from the vault instead of the file.
///
/// # Errors
/// Returns every [`reveal_as_internal_principal`] failure, so a denied prompt surfaces as a refusal
/// rather than as "every provider unconfigured".
pub fn provider_statuses_from_vault(
    broker: &Broker,
    presence: &dyn Presence,
) -> Result<Vec<crate::cloud_host::secrets::ProviderStatus>, CloudSecretsError> {
    let values = cached_or_reveal(broker, presence)?;
    Ok(crate::cloud_host::secrets::provider_statuses_with(|key| {
        values.get(key).cloned()
    }))
}

/// Writes one provider key into its vault item, or reports that no item holds it yet.
///
/// Returns `Ok(None)` when the provider has no item, which is the only signal the desktop write
/// path treats as "write the file instead". The write goes through `owner_item_update`, so the
/// broker asks for presence itself and the caller does not prompt twice.
///
/// # Errors
/// Returns a store, identity, or item-write failure.
pub fn set_provider_key(
    broker: &Broker,
    key: &str,
    value: Option<&str>,
) -> Result<Option<Vec<crate::cloud_host::secrets::ProviderStatus>>, CloudSecretsError> {
    let Some(provider) = provider_for_key(key) else {
        return Err(CloudSecretsError::Add(format!(
            "`{key}` is not a cloud provider key"
        )));
    };
    let items = broker
        .owner_items_list()
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    let title = item_title(provider);
    let Some(summary) = items
        .into_iter()
        .find(|entry| entry.title == title && is_cloud_item(&entry.tags))
    else {
        return Ok(None);
    };

    let current = broker
        .owner_reveal(&summary.id)
        .map_err(|error| CloudSecretsError::Inspect(error.to_string()))?;
    let mut payload = parse_item_payload(current.as_str());
    match value.map(str::trim) {
        Some(text) if !text.is_empty() => {
            if text.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
                return Err(CloudSecretsError::Add(format!(
                    "the value for `{key}` must be one line without control characters"
                )));
            }
            payload.insert(key.to_owned(), text.to_owned());
        }
        // An empty or absent value clears the key, matching `save_var_in`'s behaviour.
        _ => {
            payload.remove(key);
        }
    }
    if payload.is_empty() {
        broker
            .owner_item_delete(&summary.id)
            .map_err(|error| CloudSecretsError::Add(error.to_string()))?;
    } else {
        let rendered = payload
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("\n");
        broker
            .owner_item_update(&ItemInput {
                id: Some(summary.id.clone()),
                kind: ItemKind::ApiKey,
                title: summary.title.clone(),
                username: None,
                secret: rendered,
                origin: None,
                tags: summary.tags.clone(),
            })
            .map_err(|error| CloudSecretsError::Add(error.to_string()))?;
    }
    // Publish this provider's payload so a status computed now answers from the vault, and so a
    // later synchronous `load_var` in this process sees the key the user just saved.
    merge_into_cache(&payload);
    Ok(Some(provider_statuses_from_sources()))
}

/// Provider statuses resolved from the cache, then the plaintext file.
///
/// This is what a caller reports after a write: the vault half is whatever has been revealed or
/// just written, and a provider that still lives only in the file keeps its file answer.
#[must_use]
pub fn provider_statuses_from_sources() -> Vec<crate::cloud_host::secrets::ProviderStatus> {
    let file = secrets_file_path();
    crate::cloud_host::secrets::provider_statuses_with(|key| {
        cached(key).or_else(|| {
            file.as_deref()
                .and_then(|path| crate::cloud_host::secrets::load_var_from(path, key))
        })
    })
}

/// Adds one provider's payload to the cache without dropping providers already revealed.
pub fn merge_into_cache(payload: &BTreeMap<String, String>) {
    let mut guard = cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let values = guard.get_or_insert_with(BTreeMap::new);
    for (key, value) in payload {
        values.insert(key.clone(), value.clone());
    }
}

/// Publishes revealed values to the synchronous `load_var` path.
pub fn cache_install(values: BTreeMap<String, String>) {
    *cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(values);
}

/// Drops the cached values, so a later read falls back to the env file.
pub fn cache_clear() {
    *cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// One cached value, without touching the store or prompting.
#[must_use]
pub fn cached(key: &str) -> Option<String> {
    cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|values| values.get(key).cloned())
}

/// Whether any value is cached, so a caller can skip a redundant prompt.
#[must_use]
pub fn cache_is_populated() -> bool {
    cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

fn cache_snapshot() -> Option<BTreeMap<String, String>> {
    cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn cache() -> &'static RwLock<Option<BTreeMap<String, String>>> {
    static CACHE: RwLock<Option<BTreeMap<String, String>>> = RwLock::new(None);
    &CACHE
}

/// Path of the legacy plaintext file, or `None` when it cannot be resolved.
#[must_use]
pub fn secrets_file_path() -> Option<PathBuf> {
    crate::cloud_host::secrets::secrets_file_path()
}

#[cfg(not(test))]
mod keyring_backend;
#[cfg(not(test))]
pub use keyring_backend::OsKeyring;

#[cfg(test)]
mod tests;
