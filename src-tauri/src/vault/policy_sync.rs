//! Signed, age-sealed owner policy sync across active vault devices.
//!
//! Owner policy travels as ONE signed, age-sealed [`SealedVaultPolicyRecord`] carried inside
//! `VaultMailboxEnvelope::Policy` (via [`VaultPolicySyncHook`] implementing [`VaultPolicyHook`])
//! and over direct paired-host sync (`GET/POST /api/v1/vault/policy`).
//!
//! Security and merge invariants:
//! * **Active-device signer check**: A machine applies a remote policy ONLY when its Ed25519
//!   signature over [`POLICY_SYNC_DOMAIN`] verifies against an enrolled, unrevoked vault device
//!   in `store.devices`. A policy signed by a removed, revoked, or unknown device (or with a
//!   tampered signature/ciphertext) is refused and recorded as a typed refusal for the Vault UI.
//! * **Local-only exclusions**: Rules bound to one machine's sessions or local filesystem paths,
//!   and the internal cloud secrets rule (`ferryx:internal:cloud_host`), are stripped before export
//!   and ignored on import. Leases, session tokens, principals, and audit logs never leave this
//!   machine. On apply, this machine's local-only rules and internal cloud rule are re-attached
//!   before calling [`Broker::apply_synced_policy`].
//! * **Stricter-wins concurrent merge**: When two devices edit policy concurrently (neither rev is
//!   in the other's causal ancestors), matching rules merge via a commutative, associative,
//!   idempotent join-semilattice where `deny > ask > allow`, shorter TTL wins, smaller `max_uses`
//!   wins, and `deny`/`ask` rules are placed ahead of `allow` rules so an `allow` never loosens a
//!   concurrent `deny` or `ask`. Every tightened rule is recorded in [`PolicySyncMergeNotice`].
//! * **Broker boundary**: Remote policy application ALWAYS goes through
//!   [`Broker::apply_synced_policy`] (no presence prompt, locally re-signed, updates live policy,
//!   writes signed audit entry) and is NEVER exposed through `dispatch_owner` or agent sockets.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD},
    Engine as _,
};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::policy::{
    load_policy, Policy, RuleAction, DEFAULT_MAX_USES, DEFAULT_TTL, MAX_TTL,
};
use keyferryx_core::service::Broker;
use keyferryx_core::store::{Device, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::browser::sync::SyncError;

use super::account_mailbox::{SealedVaultPolicyRecord, VaultPolicyHook};
use super::broker_host::VaultBrokerSlot;
use super::cloud_secrets;

/// Domain separator binding both the age-sealed plaintext and Ed25519 signature of synced policy.
pub const POLICY_SYNC_DOMAIN: &[u8] = b"ferryx-vault-policy-sync-v1\0";
/// Domain separator used to derive a deterministic causal merge revision id.
const POLICY_MERGE_REV_DOMAIN: &[u8] = b"ferryx-vault-policy-merge-v1\0";
/// Schema version carried inside [`PolicySyncPayloadV1`].
pub const POLICY_SYNC_PAYLOAD_VERSION: u8 = 1;
/// Vault-home file persisting causal policy sync metadata, merge notices, and refusals.
pub const POLICY_SYNC_STATE_FILE: &str = "policy-sync-state.json";
/// Upper bound on causal ancestor revisions retained in policy sync metadata.
const MAX_POLICY_ANCESTORS: usize = 64;
/// Upper bound on a sealed policy record accepted over paired-host HTTP.
pub const MAX_SEALED_POLICY_JSON_BYTES: usize = 128 * 1024;

static POLICY_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Failures raised while exporting, verifying, merging, or applying a synced owner policy.
#[derive(Debug, Error)]
pub enum PolicySyncError {
    #[error("refused policy signed by removed, revoked, or unknown device `{signer_device_id}`")]
    UntrustedSigner { signer_device_id: String },
    #[error("refused policy with invalid or tampered device signature")]
    InvalidSignature { signer_device_id: String },
    #[error("policy sync payload is malformed: {0}")]
    MalformedPayload(String),
    #[error("sealed policy could not be decrypted for this device")]
    DecryptFailed,
    #[error("synced policy failed schema validation: {0}")]
    InvalidPolicy(String),
    #[error("could not re-attach local rules: {0}")]
    LocalRuleMergeFailed(String),
    #[error("vault broker is unavailable")]
    BrokerUnavailable,
    #[error("failed to apply synced policy to broker: {0}")]
    ApplyFailed(String),
    #[error("failed to read or write policy sync state: {0}")]
    Storage(String),
}

impl PolicySyncError {
    /// Stable typed error code for UI and diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UntrustedSigner { .. } => "POLICY_UNTRUSTED_SIGNER",
            Self::InvalidSignature { .. } => "POLICY_BAD_SIGNATURE",
            Self::MalformedPayload(_) => "POLICY_MALFORMED",
            Self::DecryptFailed => "POLICY_DECRYPT_FAILED",
            Self::InvalidPolicy(_) => "INVALID_POLICY",
            Self::LocalRuleMergeFailed(_) => "POLICY_MERGE_FAILED",
            Self::BrokerUnavailable => "BROKER_UNAVAILABLE",
            Self::ApplyFailed(_) => "POLICY_APPLY_FAILED",
            Self::Storage(_) => "VAULT_STORE_ERROR",
        }
    }

    /// Plain-English message safe for display in the Vault UI (never leaks secrets or policy rules).
    #[must_use]
    pub fn plain_message(&self) -> &'static str {
        match self {
            Self::UntrustedSigner { .. } => {
                "Refused a policy update signed by a removed or unrecognized device."
            }
            Self::InvalidSignature { .. } => {
                "Refused a policy update whose device signature could not be verified."
            }
            Self::MalformedPayload(_) => "Ignored a malformed synced policy record.",
            Self::DecryptFailed => {
                "Could not decrypt the synced policy for this device yet. Wait for another active device to sync."
            }
            Self::InvalidPolicy(_) => "Refused a synced policy that failed validation.",
            Self::LocalRuleMergeFailed(_) => {
                "Could not preserve local machine policy rules during sync."
            }
            Self::BrokerUnavailable => "Vault broker is unavailable right now.",
            Self::ApplyFailed(_) => "Could not apply the synced policy locally.",
            Self::Storage(_) => "Could not read or save vault policy sync state.",
        }
    }
}

/// Canonical payload encrypted inside [`SealedVaultPolicyRecord::payload_b64`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PolicySyncPayloadV1 {
    pub version: u8,
    pub rev: String,
    #[serde(default)]
    pub ancestors: Vec<String>,
    pub edited_at_ms: u64,
    pub writer_device_id: String,
    pub portable_toml: String,
}

/// Summary of a concurrent policy merge where stricter rules won.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicySyncMergeNotice {
    pub merged_at_ms: u64,
    #[serde(default)]
    pub tightened_rules: Vec<String>,
    pub peer_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_device_name: Option<String>,
}

/// Persisted refusal record shown when a policy update from a revoked/untrusted device is blocked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicySyncRefusal {
    pub code: String,
    pub plain_message: String,
    pub signer_device_id: String,
    pub at_ms: u64,
}

/// Non-secret policy sync health snapshot surfaced by `policy.sync_status` and `sync.status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicySyncStatus {
    /// `"idle"` | `"synced"` | `"merged"` | `"refused"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_writer_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_merge: Option<PolicySyncMergeNotice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refusal: Option<PolicySyncRefusal>,
}

/// Result of applying a single incoming sealed policy record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicySyncOutcome {
    /// Incoming revision was already known or superseded locally.
    Unchanged,
    /// Incoming policy causally superseded local policy and was applied.
    Applied,
    /// Incoming policy conflicted concurrently with local policy and was merged with stricter rules winning.
    Merged(PolicySyncMergeNotice),
}

/// Persisted causal policy sync state stored at `<vault_home>/policy-sync-state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicySyncState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(default)]
    ancestors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edited_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    portable_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_synced_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_merge: Option<PolicySyncMergeNotice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_refusal: Option<PolicySyncRefusal>,
}

impl PolicySyncState {
    fn to_status(&self) -> PolicySyncStatus {
        let status = if self.last_refusal.is_some() {
            "refused"
        } else if self.last_merge.is_some() {
            "merged"
        } else if self.rev.is_some() {
            "synced"
        } else {
            "idle"
        };
        PolicySyncStatus {
            status: status.to_owned(),
            rev: self.rev.clone(),
            last_synced_at_ms: self.last_synced_at_ms.or(self.edited_at_ms),
            last_writer_device_id: self.writer_device_id.clone(),
            last_merge: self.last_merge.clone(),
            last_refusal: self.last_refusal.clone(),
        }
    }
}

/// Normalized policy rule preserving exact `keyferryx-core` TOML semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalRule {
    pub principal: String,
    pub machine: String,
    pub item: String,
    pub purpose: String,
    pub action: RuleAction,
    pub ttl_secs: u64,
    pub max_uses: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RuleMatchKey {
    principal: String,
    machine: String,
    item: String,
    purpose: String,
}

impl CanonicalRule {
    fn match_key(&self) -> RuleMatchKey {
        RuleMatchKey {
            principal: self.principal.clone(),
            machine: self.machine.clone(),
            item: self.item.clone(),
            purpose: self.purpose.clone(),
        }
    }

    fn describe_target(&self) -> String {
        format!(
            "{} / {} / {} / {}",
            self.principal, self.machine, self.item, self.purpose
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicyDocument {
    #[serde(default)]
    rule: Vec<RawRuleDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuleDocument {
    #[serde(rename = "match")]
    match_: RawMatchDocument,
    action: RuleAction,
    #[serde(default)]
    ttl: Option<String>,
    #[serde(default)]
    max_uses: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMatchDocument {
    principal: String,
    machine: String,
    item: String,
    purpose: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn random_rev() -> String {
    URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v4().as_bytes())
}

fn deterministic_merge_rev(rev_a: &str, rev_b: &str) -> String {
    let (first, second) = if rev_a <= rev_b {
        (rev_a, rev_b)
    } else {
        (rev_b, rev_a)
    };
    let mut hasher = Sha256::new();
    hasher.update(POLICY_MERGE_REV_DOMAIN);
    hasher.update(first.as_bytes());
    hasher.update(b"\0");
    hasher.update(second.as_bytes());
    let digest = hasher.finalize();
    URL_SAFE_NO_PAD.encode(&digest[..16])
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn state_path(home: &Path) -> PathBuf {
    home.join(POLICY_SYNC_STATE_FILE)
}

fn load_state(home: &Path) -> PolicySyncState {
    match std::fs::read(state_path(home)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => PolicySyncState::default(),
    }
}

fn save_state(home: &Path, state: &PolicySyncState) -> Result<(), PolicySyncError> {
    let path = state_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PolicySyncError::Storage(e.to_string()))?;
    }
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|e| PolicySyncError::Storage(e.to_string()))?;
    let seq = POLICY_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|e| PolicySyncError::Storage(e.to_string()))?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&temp);
        return Err(PolicySyncError::Storage(error.to_string()));
    }
    drop(file);
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
    }
    std::fs::rename(&temp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        PolicySyncError::Storage(e.to_string())
    })
}

/// Loads the non-secret policy sync status snapshot for `home`.
#[must_use]
pub fn load_policy_sync_status(home: &Path) -> PolicySyncStatus {
    load_state(home).to_status()
}

fn parse_duration_secs(raw: &str) -> Result<u64, PolicySyncError> {
    let invalid = || PolicySyncError::InvalidPolicy(format!("invalid duration: {raw}"));
    let mut number = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
        } else {
            break;
        }
    }
    let suffix = raw.get(number.len()..).ok_or_else(invalid)?;
    let amount: u64 = number.parse().map_err(|_| invalid())?;
    let seconds = match suffix {
        "s" => amount,
        "m" => amount.checked_mul(60).ok_or_else(invalid)?,
        "h" => amount.checked_mul(3_600).ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    let dur = Duration::from_secs(seconds);
    if dur.is_zero() || dur > MAX_TTL {
        return Err(PolicySyncError::InvalidPolicy(format!(
            "ttl must be in 1s..=24h: {raw}"
        )));
    }
    Ok(seconds)
}

fn format_duration_secs(secs: u64) -> String {
    if secs >= 3_600 && secs % 3_600 == 0 {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 && secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn action_label(action: RuleAction) -> &'static str {
    match action {
        RuleAction::Allow => "allow",
        RuleAction::Ask => "ask",
        RuleAction::Deny => "deny",
    }
}

const fn action_strictness(action: RuleAction) -> u8 {
    match action {
        RuleAction::Allow => 0,
        RuleAction::Ask => 1,
        RuleAction::Deny => 2,
    }
}

/// Parses and validates a `keyferryx-core` policy TOML into [`CanonicalRule`] entries.
pub fn parse_canonical_rules(toml_text: &str) -> Result<Vec<CanonicalRule>, PolicySyncError> {
    // First validate with keyferryx-core's authoritative parser so we never accept anything it rejects.
    Policy::from_toml(toml_text).map_err(|e| PolicySyncError::InvalidPolicy(e.to_string()))?;
    let document: RawPolicyDocument =
        toml::from_str(toml_text).map_err(|e| PolicySyncError::InvalidPolicy(e.to_string()))?;
    let mut rules = Vec::with_capacity(document.rule.len());
    for raw in document.rule {
        let ttl_secs = match raw.ttl {
            Some(ref ttl) => parse_duration_secs(ttl)?,
            None => DEFAULT_TTL.as_secs(),
        };
        let max_uses = raw.max_uses.unwrap_or(DEFAULT_MAX_USES);
        if max_uses == 0 {
            return Err(PolicySyncError::InvalidPolicy(
                "max_uses must be >= 1".into(),
            ));
        }
        rules.push(CanonicalRule {
            principal: raw.match_.principal,
            machine: raw.match_.machine,
            item: raw.match_.item,
            purpose: raw.match_.purpose,
            action: raw.action,
            ttl_secs,
            max_uses,
        });
    }
    Ok(rules)
}

/// Renders [`CanonicalRule`] entries into valid, deterministic `keyferryx-core` TOML.
pub fn render_rules_toml(rules: &[CanonicalRule]) -> Result<String, PolicySyncError> {
    let mut out = String::new();
    for (idx, rule) in rules.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("[[rule]]\n");
        out.push_str(&format!("action = \"{}\"\n", action_label(rule.action)));
        if rule.ttl_secs != DEFAULT_TTL.as_secs() {
            out.push_str(&format!(
                "ttl = \"{}\"\n",
                format_duration_secs(rule.ttl_secs)
            ));
        }
        if rule.max_uses != DEFAULT_MAX_USES {
            out.push_str(&format!("max_uses = {}\n", rule.max_uses));
        }
        out.push_str("[rule.match]\n");
        out.push_str(&format!(
            "principal = {}\n",
            toml::Value::String(rule.principal.clone())
        ));
        out.push_str(&format!(
            "machine = {}\n",
            toml::Value::String(rule.machine.clone())
        ));
        out.push_str(&format!(
            "item = {}\n",
            toml::Value::String(rule.item.clone())
        ));
        out.push_str(&format!(
            "purpose = {}\n",
            toml::Value::String(rule.purpose.clone())
        ));
    }
    Policy::from_toml(&out).map_err(|e| PolicySyncError::InvalidPolicy(e.to_string()))?;
    Ok(out)
}

/// Returns `true` when `rule` is the internal cloud provider secrets rule.
#[must_use]
pub fn is_internal_cloud_rule(rule: &CanonicalRule) -> bool {
    rule.principal == cloud_secrets::INTERNAL_CLOUD_PRINCIPAL
        || rule.principal.starts_with("ferryx:internal:")
}

fn looks_like_local_path(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("\\\\")
        || trimmed.starts_with("path:")
    {
        return true;
    }
    // Windows drive prefix like `C:\...` or `C:/...`
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    trimmed.contains(".ferryx-worktrees")
        || trimmed.contains(".orca-worktrees")
        || trimmed.contains("/Users/")
        || trimmed.contains("/home/")
        || trimmed.contains("/tmp/")
        || trimmed.contains("/var/")
        || trimmed.contains("\\Users\\")
        || trimmed.contains("\\AppData\\")
        || trimmed.contains(":path:")
}

fn looks_like_local_session_principal(principal: &str) -> bool {
    let trimmed = principal.trim();
    trimmed.starts_with("ferryx:")
        || trimmed.starts_with("session:")
        || trimmed.starts_with("pane:")
        || trimmed.starts_with("local:")
        || trimmed.contains(":session:")
        || trimmed.contains(":pane:")
}

fn looks_like_local_only_machine(machine: &str) -> bool {
    matches!(
        machine.trim().to_ascii_lowercase().as_str(),
        "local" | "localhost" | "127.0.0.1" | "::1"
    )
}

/// Returns `true` for rules that MUST stay local to one machine and NEVER be synced:
/// * internal cloud secrets rule (`ferryx:internal:cloud_host` / `ferryx:internal:*`),
/// * rules bound to one machine's pane/session principals (`ferryx:...`, `session:...`, `pane:...`),
/// * rules bound to local filesystem/worktree paths,
/// * rules bound explicitly to `localhost` / `local`.
#[must_use]
pub fn is_local_only_rule(rule: &CanonicalRule) -> bool {
    if is_internal_cloud_rule(rule) {
        return true;
    }
    if looks_like_local_session_principal(&rule.principal) {
        return true;
    }
    if looks_like_local_only_machine(&rule.machine) {
        return true;
    }
    if looks_like_local_path(&rule.principal) || looks_like_local_path(&rule.machine) {
        return true;
    }
    if let Some(tag) = rule.item.strip_prefix("tag:") {
        if looks_like_local_path(tag)
            || tag.contains('/')
            || tag.contains('\\')
            || tag.starts_with("session:")
            || tag.starts_with("pane:")
        {
            return true;
        }
    }
    false
}

/// Splits a policy into `(local_only_rules, portable_rules, had_internal_cloud_rule)`.
pub fn split_local_and_portable_rules(
    toml_text: &str,
) -> Result<(Vec<CanonicalRule>, Vec<CanonicalRule>, bool), PolicySyncError> {
    let all = parse_canonical_rules(toml_text)?;
    let mut local_only = Vec::new();
    let mut portable = Vec::new();
    let mut had_cloud = false;
    for rule in all {
        if is_internal_cloud_rule(&rule) {
            had_cloud = true;
            local_only.push(rule);
        } else if is_local_only_rule(&rule) {
            local_only.push(rule);
        } else {
            portable.push(rule);
        }
    }
    Ok((local_only, portable, had_cloud))
}

fn glob_covers(broader: &str, narrower: &str) -> bool {
    if broader == "*" || broader == narrower {
        return true;
    }
    if let Some(prefix) = broader.strip_suffix('*') {
        if !prefix.contains(['*', '?']) {
            return narrower.starts_with(prefix);
        }
    }
    false
}

fn rule_covers(broader: &CanonicalRule, narrower: &CanonicalRule) -> bool {
    glob_covers(&broader.principal, &narrower.principal)
        && glob_covers(&broader.machine, &narrower.machine)
        && (broader.item == "*" || broader.item == narrower.item)
        && (broader.purpose == "*" || broader.purpose == narrower.purpose)
}

/// Merges two concurrent portable rule sets using a stricter-wins join-semilattice.
///
/// Properties:
/// * Matching `(principal, machine, item, purpose)` rules combine with:
///   - `action = max_strictness(a.action, b.action)` (`deny > ask > allow`),
///   - `ttl_secs = min(a.ttl_secs, b.ttl_secs)`,
///   - `max_uses = min(a.max_uses, b.max_uses)`.
/// * An `allow` rule on one side is never allowed to loosen a covering `deny` or `ask` rule on
///   the other side; covering stricter rules win and are reported in `tightened_rules`.
/// * Merged rules are deterministically ordered with `deny` first, then `ask`, then `allow`
///   (and lexicographically by matcher within each tier), making the merge commutative,
///   associative, and idempotent across replicas.
#[must_use]
pub fn merge_concurrent_portable_rules(
    local: &[CanonicalRule],
    incoming: &[CanonicalRule],
) -> (Vec<CanonicalRule>, Vec<String>) {
    let mut local_map: BTreeMap<RuleMatchKey, CanonicalRule> = BTreeMap::new();
    for rule in local {
        local_map
            .entry(rule.match_key())
            .and_modify(|existing| *existing = tighten_pair(existing, rule).0)
            .or_insert_with(|| rule.clone());
    }
    let mut incoming_map: BTreeMap<RuleMatchKey, CanonicalRule> = BTreeMap::new();
    for rule in incoming {
        incoming_map
            .entry(rule.match_key())
            .and_modify(|existing| *existing = tighten_pair(existing, rule).0)
            .or_insert_with(|| rule.clone());
    }

    let mut all_keys: BTreeSet<RuleMatchKey> = BTreeSet::new();
    all_keys.extend(local_map.keys().cloned());
    all_keys.extend(incoming_map.keys().cloned());

    let mut merged: Vec<CanonicalRule> = Vec::with_capacity(all_keys.len());
    let mut tightened: Vec<String> = Vec::new();

    for key in all_keys {
        match (local_map.get(&key), incoming_map.get(&key)) {
            (Some(a), Some(b)) => {
                let (combined, changes) = tighten_pair(a, b);
                if !changes.is_empty() {
                    tightened.push(format!("{}: {}", combined.describe_target(), changes.join("; ")));
                }
                merged.push(combined);
            }
            (Some(only_local), None) => {
                if only_local.action == RuleAction::Allow {
                    if let Some(stricter) = incoming_map.values().find(|other| {
                        action_strictness(other.action) > action_strictness(RuleAction::Allow)
                            && rule_covers(other, only_local)
                    }) {
                        tightened.push(format!(
                            "{}: allow overridden by concurrent {} rule ({})",
                            only_local.describe_target(),
                            action_label(stricter.action),
                            stricter.describe_target()
                        ));
                        continue;
                    }
                }
                merged.push(only_local.clone());
            }
            (None, Some(only_incoming)) => {
                if only_incoming.action == RuleAction::Allow {
                    if let Some(stricter) = local_map.values().find(|other| {
                        action_strictness(other.action) > action_strictness(RuleAction::Allow)
                            && rule_covers(other, only_incoming)
                    }) {
                        tightened.push(format!(
                            "{}: allow overridden by concurrent {} rule ({})",
                            only_incoming.describe_target(),
                            action_label(stricter.action),
                            stricter.describe_target()
                        ));
                        continue;
                    }
                }
                if only_incoming.action != RuleAction::Allow {
                    tightened.push(format!(
                        "{}: added concurrent {} rule",
                        only_incoming.describe_target(),
                        action_label(only_incoming.action)
                    ));
                }
                merged.push(only_incoming.clone());
            }
            (None, None) => {}
        }
    }

    // Strictness-first deterministic order ensures first-match-wins evaluation can never let an
    // `allow` shadow a `deny` or `ask`, and guarantees identical output on all replicas.
    merged.sort_by(|a, b| {
        action_strictness(b.action)
            .cmp(&action_strictness(a.action))
            .then_with(|| a.principal.cmp(&b.principal))
            .then_with(|| a.machine.cmp(&b.machine))
            .then_with(|| a.item.cmp(&b.item))
            .then_with(|| a.purpose.cmp(&b.purpose))
    });
    tightened.sort();
    tightened.dedup();
    (merged, tightened)
}

fn tighten_pair(a: &CanonicalRule, b: &CanonicalRule) -> (CanonicalRule, Vec<String>) {
    let stricter_action = if action_strictness(a.action) >= action_strictness(b.action) {
        a.action
    } else {
        b.action
    };
    let looser_action = if action_strictness(a.action) <= action_strictness(b.action) {
        a.action
    } else {
        b.action
    };
    let min_ttl = a.ttl_secs.min(b.ttl_secs);
    let max_ttl = a.ttl_secs.max(b.ttl_secs);
    let min_uses = a.max_uses.min(b.max_uses);
    let max_uses = a.max_uses.max(b.max_uses);

    let mut changes = Vec::new();
    if stricter_action != looser_action {
        changes.push(format!(
            "action {} -> {}",
            action_label(looser_action),
            action_label(stricter_action)
        ));
    }
    if min_ttl != max_ttl {
        changes.push(format!(
            "ttl {} -> {}",
            format_duration_secs(max_ttl),
            format_duration_secs(min_ttl)
        ));
    }
    if min_uses != max_uses {
        changes.push(format!("max_uses {max_uses} -> {min_uses}"));
    }

    let combined = CanonicalRule {
        principal: a.principal.clone(),
        machine: a.machine.clone(),
        item: a.item.clone(),
        purpose: a.purpose.clone(),
        action: stricter_action,
        ttl_secs: min_ttl,
        max_uses: min_uses,
    };
    (combined, changes)
}

/// Reads the verified local policy TOML text from `store` (unwrapping `SignedPolicy`).
///
/// Returns `Ok(None)` when no policy has ever been installed in `store`, and `Err` when the
/// stored policy failed signature/integrity verification.
fn read_verified_store_policy_toml(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<Option<String>, PolicySyncError> {
    let Some(bytes) = store
        .get_meta("policy")
        .map_err(|e| PolicySyncError::Storage(e.to_string()))?
    else {
        return Ok(None);
    };
    let (_, integrity) = load_policy(store, identity.verifying_key());
    if let Some(event) = integrity {
        return Err(PolicySyncError::InvalidPolicy(format!(
            "local policy integrity failure: {event}"
        )));
    }
    let envelope: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| PolicySyncError::MalformedPayload(e.to_string()))?;
    let toml_text = envelope
        .get("toml")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| PolicySyncError::MalformedPayload("missing policy toml field".into()))?;
    Ok(Some(toml_text.to_owned()))
}

fn push_ancestor(ancestors: &mut Vec<String>, rev: String) {
    if rev.is_empty() || ancestors.iter().any(|existing| existing == &rev) {
        return;
    }
    ancestors.push(rev);
    if ancestors.len() > MAX_POLICY_ANCESTORS {
        let excess = ancestors.len() - MAX_POLICY_ANCESTORS;
        ancestors.drain(0..excess);
    }
}

fn merge_ancestors(a: &[String], b: &[String], extra: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for item in a.iter().chain(b.iter()) {
        push_ancestor(&mut out, item.clone());
    }
    for item in extra {
        if !item.is_empty() {
            push_ancestor(&mut out, (*item).to_owned());
        }
    }
    out
}

/// Records a local owner policy edit (`policy.apply`) into `<vault_home>/policy-sync-state.json`
/// so subsequent syncs recognize this edit as causally descending from the prior revision.
pub fn record_local_policy_edit(
    home: &Path,
    writer_device_id: DeviceId,
    full_toml: &str,
) -> Result<(), PolicySyncError> {
    let (_, portable, _) = split_local_and_portable_rules(full_toml)?;
    let portable_toml = render_rules_toml(&portable)?;
    let portable_hash = sha256_hex(portable_toml.as_bytes());
    let mut state = load_state(home);
    if state.rev.is_none() && portable.is_empty() {
        return Ok(());
    }
    if state.portable_hash.as_deref() == Some(portable_hash.as_str()) && state.rev.is_some() {
        return Ok(());
    }
    if let Some(prev_rev) = state.rev.take() {
        push_ancestor(&mut state.ancestors, prev_rev);
    }
    let now = now_ms();
    state.rev = Some(random_rev());
    state.edited_at_ms = Some(now);
    state.writer_device_id = Some(writer_device_id.to_string());
    state.portable_hash = Some(portable_hash);
    state.last_merge = None;
    save_state(home, &state)
}

/// Ensures `state` reflects the current local store's portable rules, minting a fresh causal rev
/// if the policy was edited directly via `Broker::owner_policy_apply`.
fn sync_state_with_local_store(
    home: &Path,
    identity: &Identity,
    local_portable_toml: &str,
    has_installed_policy: bool,
) -> Result<PolicySyncState, PolicySyncError> {
    let mut state = load_state(home);
    if state.rev.is_none() && (!has_installed_policy || local_portable_toml.is_empty()) {
        return Ok(state);
    }
    let hash = sha256_hex(local_portable_toml.as_bytes());
    if state.portable_hash.as_deref() != Some(hash.as_str()) || state.rev.is_none() {
        if let Some(prev_rev) = state.rev.take() {
            push_ancestor(&mut state.ancestors, prev_rev);
        }
        state.rev = Some(random_rev());
        state.edited_at_ms = Some(now_ms());
        state.writer_device_id = Some(identity.device_id().to_string());
        state.portable_hash = Some(hash);
        save_state(home, &state)?;
    }
    Ok(state)
}

fn policy_signed_message(
    signer_device_id: &str,
    recipient_device_ids: &[String],
    ciphertext: &[u8],
) -> Vec<u8> {
    let mut sorted_recipients: Vec<&str> =
        recipient_device_ids.iter().map(String::as_str).collect();
    sorted_recipients.sort_unstable();
    sorted_recipients.dedup();

    let mut message = Vec::with_capacity(256);
    message.extend_from_slice(POLICY_SYNC_DOMAIN);
    message.extend_from_slice(b"signature\0");
    message.extend_from_slice(signer_device_id.as_bytes());
    message.push(0);
    message.extend_from_slice(
        &(u32::try_from(sorted_recipients.len()).unwrap_or(u32::MAX)).to_be_bytes(),
    );
    for recipient in sorted_recipients {
        message.extend_from_slice(recipient.as_bytes());
        message.push(0);
    }
    message.extend_from_slice(&Sha256::digest(ciphertext));
    message
}

fn active_recipients(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<(Vec<String>, Vec<age::x25519::Recipient>), PolicySyncError> {
    let mut by_id: BTreeMap<String, age::x25519::Recipient> = BTreeMap::new();
    by_id.insert(identity.device_id().to_string(), identity.recipient());
    for device in store
        .list_devices()
        .map_err(|e| PolicySyncError::Storage(e.to_string()))?
    {
        if device.revoked_at.is_none() {
            by_id.insert(device.device_id.to_string(), device.x25519_recipient);
        }
    }
    let ids: Vec<String> = by_id.keys().cloned().collect();
    let recipients: Vec<age::x25519::Recipient> = by_id.into_values().collect();
    Ok((ids, recipients))
}

/// Exports the local owner policy as ONE signed, age-sealed [`SealedVaultPolicyRecord`].
///
/// Strips all local-only rules (session/path rules, internal cloud rule) before sealing.
/// Returns `Ok(None)` when no local policy has ever been set or synced (so a fresh machine
/// never overwrites an existing policy in the mailbox).
pub fn export_sealed_policy(
    home: &Path,
    store: &Store<'_>,
    identity: &Identity,
) -> Result<Option<SealedVaultPolicyRecord>, PolicySyncError> {
    let maybe_local = read_verified_store_policy_toml(store, identity)?;
    let (has_installed, portable_toml) = match maybe_local {
        Some(full_toml) => {
            let (_, portable, _) = split_local_and_portable_rules(&full_toml)?;
            (true, render_rules_toml(&portable)?)
        }
        None => (false, String::new()),
    };

    let state = sync_state_with_local_store(home, identity, &portable_toml, has_installed)?;
    let Some(rev) = state.rev else {
        return Ok(None);
    };

    let signer_device_id = identity.device_id().to_string();
    let payload = PolicySyncPayloadV1 {
        version: POLICY_SYNC_PAYLOAD_VERSION,
        rev,
        ancestors: state.ancestors,
        edited_at_ms: state.edited_at_ms.unwrap_or_else(now_ms),
        writer_device_id: signer_device_id.clone(),
        portable_toml,
    };
    let json_bytes = serde_json::to_vec(&payload)
        .map_err(|e| PolicySyncError::MalformedPayload(e.to_string()))?;
    let mut plaintext = Vec::with_capacity(POLICY_SYNC_DOMAIN.len() + json_bytes.len());
    plaintext.extend_from_slice(POLICY_SYNC_DOMAIN);
    plaintext.extend_from_slice(&json_bytes);

    let (recipient_device_ids, recipients) = active_recipients(store, identity)?;
    let ciphertext = keyferryx_core::crypto::encrypt(&plaintext, &recipients)
        .map_err(|_| PolicySyncError::Storage("age encryption failed".into()))?;
    let signature = identity.sign(&policy_signed_message(
        &signer_device_id,
        &recipient_device_ids,
        &ciphertext,
    ));

    Ok(Some(SealedVaultPolicyRecord {
        recipient_device_ids,
        signer_device_id,
        payload_b64: BASE64.encode(&ciphertext),
        signature_b64: BASE64.encode(signature.to_bytes()),
    }))
}

fn record_refusal(home: &Path, error: &PolicySyncError, signer_device_id: &str) {
    let mut state = load_state(home);
    state.last_refusal = Some(PolicySyncRefusal {
        code: error.code().to_owned(),
        plain_message: error.plain_message().to_owned(),
        signer_device_id: signer_device_id.to_owned(),
        at_ms: now_ms(),
    });
    let _ = save_state(home, &state);
}

fn find_active_signer<'a>(
    devices: &'a [Device],
    signer_device_id: &str,
) -> Option<&'a Device> {
    devices.iter().find(|device| {
        device.device_id.to_string() == signer_device_id && device.revoked_at.is_none()
    })
}

/// Verifies, decrypts, merges (if concurrent), re-attaches local/cloud rules, and applies
/// `sealed` through [`Broker::apply_synced_policy`].
///
/// Refuses any record signed by a removed, revoked, or unknown device (or with an invalid
/// signature) and persists the refusal in `<vault_home>/policy-sync-state.json` without ever
/// calling `apply_synced_policy`.
pub fn apply_sealed_policy_with_broker(
    home: &Path,
    store: &Store<'_>,
    identity: &Identity,
    broker: &Broker,
    sealed: &SealedVaultPolicyRecord,
) -> Result<PolicySyncOutcome, PolicySyncError> {
    let own_id = identity.device_id().to_string();

    // 1. Parse and verify signer is an ACTIVE (unrevoked) enrolled vault device.
    let signer_id: DeviceId = sealed.signer_device_id.parse().map_err(|_| {
        let err = PolicySyncError::UntrustedSigner {
            signer_device_id: sealed.signer_device_id.clone(),
        };
        record_refusal(home, &err, &sealed.signer_device_id);
        err
    })?;

    let devices = store
        .list_devices()
        .map_err(|e| PolicySyncError::Storage(e.to_string()))?;

    let (signer_verifying_key, peer_device_name) = if sealed.signer_device_id == own_id {
        (identity.verifying_key(), None)
    } else {
        let Some(device) = find_active_signer(&devices, &sealed.signer_device_id) else {
            let err = PolicySyncError::UntrustedSigner {
                signer_device_id: sealed.signer_device_id.clone(),
            };
            record_refusal(home, &err, &sealed.signer_device_id);
            return Err(err);
        };
        let vk = VerifyingKey::from_bytes(&device.ed25519_pub).map_err(|_| {
            let err = PolicySyncError::UntrustedSigner {
                signer_device_id: sealed.signer_device_id.clone(),
            };
            record_refusal(home, &err, &sealed.signer_device_id);
            err
        })?;
        (vk, Some(device.name.clone()))
    };

    // 2. Decode and verify Ed25519 signature over domain-separated preimage BEFORE decryption.
    let ciphertext = BASE64
        .decode(sealed.payload_b64.as_bytes())
        .map_err(|e| PolicySyncError::MalformedPayload(e.to_string()))?;
    let signature_bytes = BASE64
        .decode(sealed.signature_b64.as_bytes())
        .map_err(|_| {
            let err = PolicySyncError::InvalidSignature {
                signer_device_id: sealed.signer_device_id.clone(),
            };
            record_refusal(home, &err, &sealed.signer_device_id);
            err
        })?;
    let signature = Signature::from_slice(&signature_bytes).map_err(|_| {
        let err = PolicySyncError::InvalidSignature {
            signer_device_id: sealed.signer_device_id.clone(),
        };
        record_refusal(home, &err, &sealed.signer_device_id);
        err
    })?;
    let preimage = policy_signed_message(
        &sealed.signer_device_id,
        &sealed.recipient_device_ids,
        &ciphertext,
    );
    if signer_verifying_key.verify(&preimage, &signature).is_err() {
        let err = PolicySyncError::InvalidSignature {
            signer_device_id: sealed.signer_device_id.clone(),
        };
        record_refusal(home, &err, &sealed.signer_device_id);
        return Err(err);
    }

    // 3. Decrypt age payload and check domain separator prefix.
    let decrypted = keyferryx_core::crypto::decrypt(&ciphertext, identity)
        .map_err(|_| PolicySyncError::DecryptFailed)?;
    let Some(json_body) = decrypted.strip_prefix(POLICY_SYNC_DOMAIN) else {
        return Err(PolicySyncError::MalformedPayload(
            "missing policy sync domain prefix".into(),
        ));
    };
    let payload: PolicySyncPayloadV1 = serde_json::from_slice(json_body)
        .map_err(|e| PolicySyncError::MalformedPayload(e.to_string()))?;
    if payload.version != POLICY_SYNC_PAYLOAD_VERSION || payload.rev.trim().is_empty() {
        return Err(PolicySyncError::MalformedPayload(
            "unsupported policy payload version or empty rev".into(),
        ));
    }
    if payload.writer_device_id != sealed.signer_device_id {
        let err = PolicySyncError::InvalidSignature {
            signer_device_id: sealed.signer_device_id.clone(),
        };
        record_refusal(home, &err, &sealed.signer_device_id);
        return Err(err);
    }

    // 4. Parse incoming policy and defensively strip any local-only / internal cloud rules.
    let (_, incoming_portable, _) = split_local_and_portable_rules(&payload.portable_toml)?;

    // 5. Load current local policy and split into local-only vs portable rules.
    let local_installed = read_verified_store_policy_toml(store, identity)?;
    let (local_only_rules, local_portable_rules, local_had_cloud_rule, has_installed_policy) =
        match local_installed {
            Some(ref full_toml) => {
                let (local_only, portable, had_cloud) = split_local_and_portable_rules(full_toml)?;
                (local_only, portable, had_cloud, true)
            }
            None => (Vec::new(), Vec::new(), false, false),
        };
    let local_portable_toml = render_rules_toml(&local_portable_rules)?;
    let mut state = sync_state_with_local_store(
        home,
        identity,
        &local_portable_toml,
        has_installed_policy,
    )?;

    // 6. Causal ordering check: self-echo, already applied, fast-forward, or concurrent merge.
    if sealed.signer_device_id == own_id
        || state.rev.as_deref() == Some(payload.rev.as_str())
        || state.ancestors.iter().any(|rev| rev == &payload.rev)
    {
        return Ok(PolicySyncOutcome::Unchanged);
    }

    let is_fast_forward = match state.rev.as_deref() {
        None => true,
        Some(local_rev) => payload.ancestors.iter().any(|rev| rev == local_rev),
    };

    let (final_portable, next_rev, next_ancestors, merge_notice) = if is_fast_forward {
        let extra_ancestors: Vec<&str> = state.rev.as_deref().into_iter().collect();
        let mut ancestors =
            merge_ancestors(&state.ancestors, &payload.ancestors, &extra_ancestors);
        ancestors.retain(|rev| rev != &payload.rev);
        (incoming_portable, payload.rev.clone(), ancestors, None)
    } else {
        let local_rev = state.rev.as_deref().unwrap_or_default();
        let (merged_rules, tightened_rules) =
            merge_concurrent_portable_rules(&local_portable_rules, &incoming_portable);
        let merged_rev = deterministic_merge_rev(local_rev, &payload.rev);
        let ancestors = merge_ancestors(
            &state.ancestors,
            &payload.ancestors,
            &[local_rev, payload.rev.as_str()],
        );
        let notice = PolicySyncMergeNotice {
            merged_at_ms: now_ms(),
            tightened_rules,
            peer_device_id: sealed.signer_device_id.clone(),
            peer_device_name,
        };
        (merged_rules, merged_rev, ancestors, Some(notice))
    };

    // 7. Re-attach this machine's local-only rules on top of synced portable rules and ensure the
    //    internal cloud secrets rule is preserved via `cloud_secrets::merge_internal_rule`.
    let mut combined_rules: Vec<CanonicalRule> =
        Vec::with_capacity(local_only_rules.len() + final_portable.len());
    for local_rule in local_only_rules {
        if !combined_rules.iter().any(|existing| existing == &local_rule) {
            combined_rules.push(local_rule);
        }
    }
    combined_rules.extend(final_portable.iter().cloned());

    let mut final_toml = render_rules_toml(&combined_rules)?;
    if local_had_cloud_rule {
        final_toml = cloud_secrets::merge_internal_rule(&final_toml)
            .map_err(|e| PolicySyncError::LocalRuleMergeFailed(e.to_string()))?;
    }

    // 8. Apply via Todo 1's `Broker::apply_synced_policy` (re-checks active signer in store,
    //    re-signs locally with monotonic revision, updates live policy, writes signed audit).
    broker
        .apply_synced_policy(&final_toml, signer_id)
        .map_err(|e| PolicySyncError::ApplyFailed(e.to_string()))?;

    // 9. Persist updated causal metadata and sync telemetry.
    let final_portable_toml = render_rules_toml(&final_portable)?;
    let now = now_ms();
    state.rev = Some(next_rev);
    state.ancestors = next_ancestors;
    state.edited_at_ms = Some(payload.edited_at_ms.max(now));
    state.writer_device_id = Some(if merge_notice.is_some() {
        own_id
    } else {
        sealed.signer_device_id.clone()
    });
    state.portable_hash = Some(sha256_hex(final_portable_toml.as_bytes()));
    state.last_synced_at_ms = Some(now);
    if let Some(ref notice) = merge_notice {
        state.last_merge = Some(notice.clone());
    }
    save_state(home, &state)?;

    Ok(match merge_notice {
        Some(notice) => PolicySyncOutcome::Merged(notice),
        None => PolicySyncOutcome::Applied,
    })
}

enum PolicyApplyTarget {
    Slot(Arc<VaultBrokerSlot>),
    Broker(Arc<Broker>),
}

/// Production & test [`VaultPolicyHook`] plugging owner policy sync into [`VaultAccountMailbox`].
pub struct VaultPolicySyncHook {
    target: PolicyApplyTarget,
}

impl VaultPolicySyncHook {
    /// Production hook resolving the live broker from the daemon's [`VaultBrokerSlot`].
    #[must_use]
    pub fn for_broker_slot(vault: Arc<VaultBrokerSlot>) -> Self {
        Self {
            target: PolicyApplyTarget::Slot(vault),
        }
    }

    /// Direct hook bound to a live [`Broker`] instance (useful in hermetic multi-machine tests).
    #[must_use]
    pub fn for_broker(broker: Arc<Broker>) -> Self {
        Self {
            target: PolicyApplyTarget::Broker(broker),
        }
    }

    fn resolve_broker(&self) -> Option<Arc<Broker>> {
        match &self.target {
            PolicyApplyTarget::Broker(broker) => Some(Arc::clone(broker)),
            PolicyApplyTarget::Slot(slot) => {
                if let Some(broker) = slot.try_broker() {
                    return Some(broker);
                }
                let slot = Arc::clone(slot);
                match tokio::runtime::Handle::try_current() {
                    Ok(handle) => handle.block_on(slot.broker()),
                    Err(_) => tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok()?
                        .block_on(slot.broker()),
                }
            }
        }
    }
}

impl VaultPolicyHook for VaultPolicySyncHook {
    fn export_sealed_policy(
        &self,
        home: &Path,
        store: &Store<'_>,
        identity: &Identity,
    ) -> Result<Option<SealedVaultPolicyRecord>, SyncError> {
        export_sealed_policy(home, store, identity)
            .map_err(|error| SyncError::Vault(error.code().to_owned()))
    }

    fn apply_sealed_policy(
        &self,
        home: &Path,
        store: &mut Store<'_>,
        identity: &Identity,
        policy: &SealedVaultPolicyRecord,
    ) -> Result<bool, SyncError> {
        let Some(broker) = self.resolve_broker() else {
            return Err(SyncError::Vault(
                PolicySyncError::BrokerUnavailable.code().to_owned(),
            ));
        };
        match apply_sealed_policy_with_broker(home, store, identity, &broker, policy) {
            Ok(PolicySyncOutcome::Unchanged) => Ok(false),
            Ok(PolicySyncOutcome::Applied | PolicySyncOutcome::Merged(_)) => Ok(true),
            // Security refusals (revoked/unknown signer, tampered signature, bad schema) are
            // persisted for the UI and must NOT abort the rest of the mailbox sync batch.
            Err(
                error @ (PolicySyncError::UntrustedSigner { .. }
                | PolicySyncError::InvalidSignature { .. }
                | PolicySyncError::MalformedPayload(_)
                | PolicySyncError::InvalidPolicy(_)
                | PolicySyncError::DecryptFailed),
            ) => {
                tracing::warn!(
                    code = error.code(),
                    "refused incoming synced vault policy record"
                );
                Ok(false)
            }
            Err(error) => Err(SyncError::Vault(error.code().to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyferryx_core::identity::{load_for_broker, MemoryStore};
    use keyferryx_core::policy::{PolicyDecision, PolicyPurposeKind, PolicyRequest};
    use keyferryx_core::presence::{Presence, PresenceMethod, ScriptedPresence};
    use keyferryx_core::service::BrokerConfig;
    use keyferryx_core::store::{Item, ItemId, ItemKind, SecretString, UnixSeconds};

    struct TestNode {
        _dir: tempfile::TempDir,
        home: PathBuf,
        identity: Identity,
        broker: Arc<Broker>,
    }

    impl TestNode {
        fn new(approvals: usize) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let home = dir.path().join("vault");
            std::fs::create_dir_all(&home).expect("mkdir");
            let device_id = DeviceId::new();
            let id_store = Arc::new(MemoryStore::default());
            let identity =
                load_for_broker(id_store.as_ref(), device_id).expect("create identity");
            let presence: Arc<dyn Presence> = Arc::new(ScriptedPresence::new(
                (0..approvals)
                    .map(|_| Ok(PresenceMethod::Scripted))
                    .collect::<Vec<_>>(),
            ));
            let config = BrokerConfig::new(home.clone(), device_id, id_store);
            let broker = Broker::start(config, presence).expect("start broker");
            Self {
                _dir: dir,
                home,
                identity,
                broker,
            }
        }

        fn open_store(&self) -> Store<'_> {
            super::super::device_sync::open_authorized_store(&self.home, &self.identity)
                .expect("open store")
        }

        fn enroll_peer(&self, peer: &TestNode, name: &str) {
            let mut store = self.open_store();
            store
                .add_device(&Device {
                    device_id: peer.identity.device_id(),
                    x25519_recipient: peer.identity.recipient(),
                    ed25519_pub: peer.identity.verifying_key().to_bytes(),
                    name: name.to_owned(),
                    added_at: UnixSeconds::new(1_700_000_000),
                    revoked_at: None,
                })
                .expect("enroll peer");
        }

        fn revoke_peer(&self, peer: &TestNode) {
            let mut store = self.open_store();
            let device = store
                .get_device(peer.identity.device_id())
                .expect("get device")
                .expect("peer exists");
            store
                .update_device(&Device {
                    revoked_at: Some(UnixSeconds::new(1_700_000_500)),
                    ..device
                })
                .expect("revoke peer");
        }
    }

    #[test]
    fn policy_sync_applies_valid_active_device_policy_and_reattaches_local_and_cloud_rules() {
        let node_a = TestNode::new(4);
        let node_b = TestNode::new(4);
        node_a.enroll_peer(&node_b, "Studio Mac");
        node_b.enroll_peer(&node_a, "MacBook Pro");

        // Node B has a local session-bound rule and the internal cloud secrets rule.
        let local_b_policy = format!(
            r#"
[[rule]]
action = "allow"
ttl = "10m"
max_uses = 2
[rule.match]
principal = "ferryx:ws-local:pane-99"
machine = "*"
item = "*"
purpose = "exec"
{}
"#,
            cloud_secrets::INTERNAL_CLOUD_RULE
        );
        node_b
            .broker
            .owner_policy_apply(&local_b_policy)
            .expect("apply local B policy");

        // Node A authors a portable policy for agents.
        let policy_a = r#"
[[rule]]
action = "allow"
ttl = "15m"
max_uses = 5
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:dev"
purpose = "exec"

[[rule]]
action = "deny"
[rule.match]
principal = "*"
machine = "*"
item = "tag:prod"
purpose = "*"
"#;
        node_a
            .broker
            .owner_policy_apply(policy_a)
            .expect("apply policy on A");
        record_local_policy_edit(&node_a.home, node_a.identity.device_id(), policy_a)
            .expect("record edit A");

        let sealed = {
            let store_a = node_a.open_store();
            export_sealed_policy(&node_a.home, &store_a, &node_a.identity)
                .expect("export from A")
                .expect("sealed record")
        };

        // Apply on B via the active-device synced policy path (no presence needed on B).
        let outcome = {
            let store_b = node_b.open_store();
            apply_sealed_policy_with_broker(
                &node_b.home,
                &store_b,
                &node_b.identity,
                &node_b.broker,
                &sealed,
            )
            .expect("apply on B")
        };
        assert_eq!(outcome, PolicySyncOutcome::Applied);

        // Live policy on B enforces A's portable rules AND still keeps B's local session rule and
        // internal cloud rule!
        let dev_item = uuid::Uuid::new_v4();
        assert_eq!(
            node_b
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "claude-code".into(),
                    machine: "studio".into(),
                    item_id: dev_item,
                    item_tags: vec!["dev".into()],
                    purpose_kind: PolicyPurposeKind::Exec,
                    is_interpreter_exec: false,
                })
                .expect("eval portable allow"),
            PolicyDecision::Allow {
                ttl: Duration::from_secs(900),
                max_uses: 5,
            }
        );

        assert!(matches!(
            node_b
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "claude-code".into(),
                    machine: "studio".into(),
                    item_id: dev_item,
                    item_tags: vec!["prod".into()],
                    purpose_kind: PolicyPurposeKind::Http,
                    is_interpreter_exec: false,
                })
                .expect("eval portable deny"),
            PolicyDecision::Deny { .. }
        ));

        // B's local session rule survived sync!
        assert_eq!(
            node_b
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "ferryx:ws-local:pane-99".into(),
                    machine: "studio".into(),
                    item_id: dev_item,
                    item_tags: vec![],
                    purpose_kind: PolicyPurposeKind::Exec,
                    is_interpreter_exec: false,
                })
                .expect("eval local session rule"),
            PolicyDecision::Allow {
                ttl: Duration::from_secs(600),
                max_uses: 2,
            }
        );

        // B's internal cloud rule survived sync!
        assert!(matches!(
            node_b
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: cloud_secrets::INTERNAL_CLOUD_PRINCIPAL.into(),
                    machine: "studio".into(),
                    item_id: dev_item,
                    item_tags: vec![cloud_secrets::CLOUD_PROVIDER_TAG.into()],
                    purpose_kind: PolicyPurposeKind::Http,
                    is_interpreter_exec: false,
                })
                .expect("eval internal cloud rule"),
            PolicyDecision::Allow { .. }
        ));

        // Audit chain on B recorded the synced policy application.
        let audit_tail = node_b.broker.owner_audit_tail(10).expect("audit tail");
        assert!(
            audit_tail
                .iter()
                .any(|line| line.contains("synced_policy")
                    && line.contains(&node_a.identity.device_id().to_string())),
            "audit must record synced_policy from A: {audit_tail:?}"
        );
    }

    #[test]
    fn policy_sync_concurrent_edits_pick_stricter_rule_and_record_merge_notice() {
        let node_a = TestNode::new(4);
        let node_b = TestNode::new(4);
        node_a.enroll_peer(&node_b, "Linux Box");
        node_b.enroll_peer(&node_a, "MacBook");

        // Both machines independently edit policy without seeing each other's edit (concurrent!).
        // A allows claude* on tag:prod with 2h / 20 uses, and allows codex* on * with 1h / 10 uses.
        let policy_a = r#"
[[rule]]
action = "allow"
ttl = "2h"
max_uses = 20
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:prod"
purpose = "exec"

[[rule]]
action = "allow"
ttl = "1h"
max_uses = 10
[rule.match]
principal = "codex*"
machine = "*"
item = "*"
purpose = "http"

[[rule]]
action = "allow"
ttl = "30m"
max_uses = 4
[rule.match]
principal = "opencode*"
machine = "*"
item = "tag:staging"
purpose = "browser"
"#;
        // B denies claude* on tag:prod, asks for opencode* with tighter 5m / 2 uses, and tightens
        // codex* TTL to 10m / 3 uses.
        let policy_b = r#"
[[rule]]
action = "deny"
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:prod"
purpose = "exec"

[[rule]]
action = "allow"
ttl = "10m"
max_uses = 3
[rule.match]
principal = "codex*"
machine = "*"
item = "*"
purpose = "http"

[[rule]]
action = "ask"
ttl = "5m"
max_uses = 2
[rule.match]
principal = "opencode*"
machine = "*"
item = "tag:staging"
purpose = "browser"
"#;
        node_a.broker.owner_policy_apply(policy_a).expect("apply A");
        record_local_policy_edit(&node_a.home, node_a.identity.device_id(), policy_a)
            .expect("record A");
        node_b.broker.owner_policy_apply(policy_b).expect("apply B");
        record_local_policy_edit(&node_b.home, node_b.identity.device_id(), policy_b)
            .expect("record B");

        let sealed_b = {
            let store_b = node_b.open_store();
            export_sealed_policy(&node_b.home, &store_b, &node_b.identity)
                .expect("export B")
                .expect("record B")
        };

        // Apply B's concurrent policy on A: stricter rules MUST win!
        let outcome = {
            let store_a = node_a.open_store();
            apply_sealed_policy_with_broker(
                &node_a.home,
                &store_a,
                &node_a.identity,
                &node_a.broker,
                &sealed_b,
            )
            .expect("merge on A")
        };
        let PolicySyncOutcome::Merged(notice) = outcome else {
            panic!("expected concurrent merge outcome, got {outcome:?}");
        };
        assert_eq!(notice.peer_device_id, node_b.identity.device_id().to_string());
        assert_eq!(notice.peer_device_name.as_deref(), Some("Linux Box"));
        assert!(
            notice.tightened_rules.len() >= 3,
            "expected all 3 tightened rules in notice: {:?}",
            notice.tightened_rules
        );

        let item_id = uuid::Uuid::new_v4();
        // 1. deny > allow for claude* on tag:prod
        assert!(matches!(
            node_a
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "claude-code".into(),
                    machine: "mac".into(),
                    item_id,
                    item_tags: vec!["prod".into()],
                    purpose_kind: PolicyPurposeKind::Exec,
                    is_interpreter_exec: false,
                })
                .expect("eval claude"),
            PolicyDecision::Deny { .. }
        ));
        // 2. tighter ttl (10m) and max_uses (3) win for codex*
        assert_eq!(
            node_a
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "codex-cli".into(),
                    machine: "mac".into(),
                    item_id,
                    item_tags: vec![],
                    purpose_kind: PolicyPurposeKind::Http,
                    is_interpreter_exec: false,
                })
                .expect("eval codex"),
            PolicyDecision::Allow {
                ttl: Duration::from_secs(600),
                max_uses: 3,
            }
        );
        // 3. ask > allow with tighter ttl (5m) and max_uses (2) for opencode*
        assert!(matches!(
            node_a
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "opencode".into(),
                    machine: "mac".into(),
                    item_id,
                    item_tags: vec!["staging".into()],
                    purpose_kind: PolicyPurposeKind::Browser,
                    is_interpreter_exec: false,
                })
                .expect("eval opencode"),
            PolicyDecision::Ask {
                ttl,
                max_uses: 2,
                ..
            } if ttl == Duration::from_secs(300)
        ));

        // Persisted status reports the merge notice for the UI.
        let status = load_policy_sync_status(&node_a.home);
        assert_eq!(status.status, "merged");
        assert_eq!(status.last_merge, Some(notice));

        // Now apply A's merged policy back onto B: B's concurrent merge produces the exact same
        // deterministic rev/policy and never loosens B's deny/ask rules.
        let sealed_a_orig = {
            let store_a = node_a.open_store();
            export_sealed_policy(&node_a.home, &store_a, &node_a.identity)
                .expect("export merged A")
                .expect("record merged A")
        };
        let outcome_b = {
            let store_b = node_b.open_store();
            apply_sealed_policy_with_broker(
                &node_b.home,
                &store_b,
                &node_b.identity,
                &node_b.broker,
                &sealed_a_orig,
            )
            .expect("apply merged on B")
        };
        assert_eq!(outcome_b, PolicySyncOutcome::Applied);
    }

    #[test]
    fn policy_sync_refuses_policy_signed_by_removed_or_revoked_device_and_reports_refusal() {
        let victim = TestNode::new(4);
        let removed_peer = TestNode::new(4);
        let stranger = TestNode::new(4);

        victim.enroll_peer(&removed_peer, "Old Laptop");
        removed_peer.enroll_peer(&victim, "Main Mac");
        stranger.enroll_peer(&victim, "Main Mac");

        // Victim installs an initial deny-all policy.
        let baseline = r#"
[[rule]]
action = "deny"
[rule.match]
principal = "*"
machine = "*"
item = "*"
purpose = "*"
"#;
        victim
            .broker
            .owner_policy_apply(baseline)
            .expect("baseline policy");

        // Removed peer signs a wide allow policy BEFORE victim revokes it.
        let malicious = r#"
[[rule]]
action = "allow"
ttl = "24h"
max_uses = 100
[rule.match]
principal = "*"
machine = "*"
item = "*"
purpose = "*"
"#;
        removed_peer
            .broker
            .owner_policy_apply(malicious)
            .expect("peer policy");
        let sealed_from_removed = {
            let store = removed_peer.open_store();
            export_sealed_policy(&removed_peer.home, &store, &removed_peer.identity)
                .expect("export")
                .expect("sealed")
        };

        // Victim revokes `removed_peer`.
        victim.revoke_peer(&removed_peer);

        // 1. Applying policy signed by revoked device MUST fail and record refusal.
        let err = {
            let store = victim.open_store();
            apply_sealed_policy_with_broker(
                &victim.home,
                &store,
                &victim.identity,
                &victim.broker,
                &sealed_from_removed,
            )
            .expect_err("revoked signer must be refused")
        };
        assert_eq!(err.code(), "POLICY_UNTRUSTED_SIGNER");
        let status = load_policy_sync_status(&victim.home);
        assert_eq!(status.status, "refused");
        let refusal = status.last_refusal.expect("refusal recorded");
        assert_eq!(refusal.code, "POLICY_UNTRUSTED_SIGNER");
        assert_eq!(
            refusal.signer_device_id,
            removed_peer.identity.device_id().to_string()
        );
        assert!(refusal.plain_message.contains("removed or unrecognized"));

        // 2. Policy signed by a completely unknown stranger MUST also be refused.
        stranger
            .broker
            .owner_policy_apply(malicious)
            .expect("stranger policy");
        let sealed_from_stranger = {
            let store = stranger.open_store();
            export_sealed_policy(&stranger.home, &store, &stranger.identity)
                .expect("export stranger")
                .expect("sealed stranger")
        };
        let stranger_err = {
            let store = victim.open_store();
            apply_sealed_policy_with_broker(
                &victim.home,
                &store,
                &victim.identity,
                &victim.broker,
                &sealed_from_stranger,
            )
            .expect_err("unknown signer must be refused")
        };
        assert_eq!(stranger_err.code(), "POLICY_UNTRUSTED_SIGNER");

        // 3. Victim's live policy is completely unchanged (still denies everything!).
        assert!(matches!(
            victim
                .broker
                .evaluate_policy(&PolicyRequest {
                    principal: "claude".into(),
                    machine: "mac".into(),
                    item_id: uuid::Uuid::new_v4(),
                    item_tags: vec![],
                    purpose_kind: PolicyPurposeKind::Exec,
                    is_interpreter_exec: false,
                })
                .expect("eval victim"),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn policy_sync_excludes_local_session_path_rules_internal_cloud_rule_leases_and_audit() {
        let node_a = TestNode::new(6);
        let node_b = TestNode::new(2);
        node_a.enroll_peer(&node_b, "Peer B");
        node_b.enroll_peer(&node_a, "Node A");

        // Populate a local secret item, session capability, and audit entries on A to confirm
        // none of those leak into the sealed policy payload.
        {
            let mut store = node_a.open_store();
            store
                .add(&Item {
                    id: ItemId::default(),
                    kind: ItemKind::ApiKey,
                    title: "SUPER_SECRET_LOCAL_TITLE".into(),
                    username: None,
                    secret: SecretString::new("sk-super-secret-never-export".to_owned()),
                    origin: Some("https://secret.example".into()),
                    tags: vec!["cloud-host".into()],
                    fields: Default::default(),
                    totp: None,
                })
                .expect("add item");
        }
        let session_token = node_a
            .broker
            .owner_mint_session_capability("ferryx:ws-1:sess-42")
            .expect("mint capability");

        let mixed_policy = format!(
            r#"
[[rule]]
action = "allow"
ttl = "30m"
max_uses = 4
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:shared"
purpose = "exec"

[[rule]]
action = "allow"
[rule.match]
principal = "ferryx:ws-1:sess-42"
machine = "*"
item = "*"
purpose = "exec"

[[rule]]
action = "allow"
[rule.match]
principal = "/Users/alice/project/.ferryx-worktrees/ws1/feat"
machine = "*"
item = "*"
purpose = "exec"

[[rule]]
action = "allow"
[rule.match]
principal = "agent-win"
machine = "C:\\Users\\alice\\work"
item = "*"
purpose = "exec"

[[rule]]
action = "allow"
[rule.match]
principal = "local-tool"
machine = "localhost"
item = "tag:path:/tmp/local-secret"
purpose = "http"
{}
"#,
            cloud_secrets::INTERNAL_CLOUD_RULE
        );
        node_a
            .broker
            .owner_policy_apply(&mixed_policy)
            .expect("apply mixed policy");

        let sealed = {
            let store = node_a.open_store();
            export_sealed_policy(&node_a.home, &store, &node_a.identity)
                .expect("export")
                .expect("sealed")
        };

        // Decrypt as B and inspect exact exported payload text.
        let ciphertext = BASE64
            .decode(sealed.payload_b64.as_bytes())
            .expect("decode b64");
        let plaintext = keyferryx_core::crypto::decrypt(&ciphertext, &node_b.identity)
            .expect("B decrypts sealed policy");
        let body = plaintext
            .strip_prefix(POLICY_SYNC_DOMAIN)
            .expect("domain prefix");
        let payload: PolicySyncPayloadV1 =
            serde_json::from_slice(body).expect("deserialize payload");

        // Portable rule IS exported:
        assert!(payload.portable_toml.contains("claude*"));
        assert!(payload.portable_toml.contains("tag:shared"));

        // Local-only rules, internal cloud rule, session tokens, secrets, and audit logs MUST NOT
        // appear anywhere in the exported payload!
        for forbidden in [
            "ferryx:ws-1:sess-42",
            "/Users/alice/project",
            ".ferryx-worktrees",
            "C:\\Users\\alice\\work",
            "localhost",
            "/tmp/local-secret",
            cloud_secrets::INTERNAL_CLOUD_PRINCIPAL,
            "SUPER_SECRET_LOCAL_TITLE",
            "sk-super-secret-never-export",
            session_token.as_str(),
            "BrokerStarted",
            "PolicyApplied",
        ] {
            assert!(
                !payload.portable_toml.contains(forbidden)
                    && !String::from_utf8_lossy(body).contains(forbidden),
                "exported policy must exclude local-only datum `{forbidden}`: {}",
                payload.portable_toml
            );
        }
    }

    #[test]
    fn policy_sync_hook_round_trips_and_refuses_without_breaking_mailbox_batch() {
        let node_a = TestNode::new(4);
        let node_b = TestNode::new(4);
        let stranger = TestNode::new(4);
        node_a.enroll_peer(&node_b, "Peer B");
        node_b.enroll_peer(&node_a, "Node A");
        stranger.enroll_peer(&node_b, "Peer B");

        let policy_a = r#"
[[rule]]
action = "allow"
ttl = "15m"
max_uses = 3
[rule.match]
principal = "claude*"
machine = "*"
item = "tag:dev"
purpose = "exec"
"#;
        node_a
            .broker
            .owner_policy_apply(policy_a)
            .expect("apply A");
        let hook_a = VaultPolicySyncHook::for_broker(Arc::clone(&node_a.broker));
        let hook_b = VaultPolicySyncHook::for_broker(Arc::clone(&node_b.broker));

        let sealed = {
            let store_a = node_a.open_store();
            hook_a
                .export_sealed_policy(&node_a.home, &store_a, &node_a.identity)
                .expect("hook export")
                .expect("sealed policy")
        };
        let applied = {
            let mut store_b = node_b.open_store();
            hook_b
                .apply_sealed_policy(&node_b.home, &mut store_b, &node_b.identity, &sealed)
                .expect("hook apply")
        };
        assert!(applied, "first application should report changed");

        // Re-applying identical rev is idempotent (Ok(false)).
        let reapplied = {
            let mut store_b = node_b.open_store();
            hook_b
                .apply_sealed_policy(&node_b.home, &mut store_b, &node_b.identity, &sealed)
                .expect("hook reapply")
        };
        assert!(!reapplied, "duplicate rev should be a no-op");

        // Refused record from unknown device returns Ok(false) (so mailbox batch continues) AND
        // persists refusal for the UI.
        stranger
            .broker
            .owner_policy_apply(policy_a)
            .expect("apply stranger");
        let hook_stranger = VaultPolicySyncHook::for_broker(Arc::clone(&stranger.broker));
        let bad_sealed = {
            let store_s = stranger.open_store();
            hook_stranger
                .export_sealed_policy(&stranger.home, &store_s, &stranger.identity)
                .expect("export stranger")
                .expect("sealed stranger")
        };
        let refused_changed = {
            let mut store_b = node_b.open_store();
            hook_b
                .apply_sealed_policy(&node_b.home, &mut store_b, &node_b.identity, &bad_sealed)
                .expect("refusal must not abort mailbox batch")
        };
        assert!(!refused_changed);
        let status = load_policy_sync_status(&node_b.home);
        assert_eq!(status.status, "refused");
        assert_eq!(
            status.last_refusal.as_ref().map(|r| r.code.as_str()),
            Some("POLICY_UNTRUSTED_SIGNER")
        );
    }
}
