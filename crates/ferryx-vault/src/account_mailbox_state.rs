//! Pure vault account-mailbox state, telemetry, removal-rotation state, policy hook trait,
//! and shared remote-approval error/verifier types.
//!
//! Kept free of `ferryx-browser-host` and `axum` dependencies so `ferryx-vault`,
//! `ferryx-browser-host`, and `ferryx-remote-gateway` share one canonical definition without
//! crate cycles.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use keyferryx_core::identity::Identity;
use keyferryx_core::store::Store;
use serde::{Deserialize, Serialize};

use crate::owner_ipc::OwnerError;
use crate::policy_sync::PolicySyncStatus;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Gateway capability advertised to paired Machine + Control devices.
pub const REMOTE_APPROVAL_CAPABILITY: &str = "remoteApprovalV1";

/// Vault-home file persisting the `vault.accountSync` explicit preference.
pub const ACCOUNT_SYNC_CONFIG_FILE: &str = "account-sync.json";
/// Vault-home file persisting non-secret account mailbox sync telemetry for `vault status`.
pub const ACCOUNT_SYNC_TELEMETRY_FILE: &str = "account-sync-telemetry.json";
/// Vault-home file persisting the resumable 5-step machine removal & key-rotation state machine.
pub const REMOVAL_ROTATION_FILE: &str = "removal-rotation.json";

/// Confirmation text displayed before removing a synced machine across browser and vault.
pub const REMOVE_MACHINE_CONFIRM_TEXT: &str = "Removing this machine revokes its vault and browser sync access, rotates your account sync key, and changes your recovery secret. Any edits the removed machine has not uploaded will be lost.";

/// Signed & sealed owner policy payload carried inside [`VaultMailboxEnvelope::Policy`].
/// Reserved for Todo 16 so sealed policy sync shares the exact same mailbox transport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedVaultPolicyRecord {
    pub recipient_device_ids: Vec<String>,
    pub signer_device_id: String,
    pub payload_b64: String,
    pub signature_b64: String,
}

/// Extensible hook for Todo 16 to sync sealed owner policy records through [`VaultAccountMailbox`].
pub trait VaultPolicyHook: Send + Sync {
    /// Returns the local sealed policy record to upload (if any).
    fn export_sealed_policy(
        &self,
        home: &Path,
        store: &Store<'_>,
        identity: &Identity,
    ) -> Result<Option<SealedVaultPolicyRecord>, String>;

    /// Applies a pulled sealed policy record received from the account mailbox.
    /// Returns `true` if local policy state changed.
    fn apply_sealed_policy(
        &self,
        home: &Path,
        store: &mut Store<'_>,
        identity: &Identity,
        policy: &SealedVaultPolicyRecord,
    ) -> Result<bool, String>;
}

/// Inner envelope stored inside the `vault` collection's outer `SyncKey` AEAD ciphertext.
///

/// Persisted `vault.accountSync` user preference stored in `<vault_home>/account-sync.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultAccountSyncConfig {
    /// `None` defaults ON whenever browser sync is enabled; `Some(false)` is the explicit off
    /// switch; `Some(true)` is explicitly enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_sync: Option<bool>,
}

impl VaultAccountSyncConfig {
    /// Effective value of `vault.accountSync`: defaults to `true` when `browser_sync_enabled` is
    /// `true`, unless explicitly switched off (`Some(false)`).
    #[must_use]
    pub const fn is_enabled(&self, browser_sync_enabled: bool) -> bool {
        match self.account_sync {
            Some(explicit) => explicit && browser_sync_enabled,
            None => browser_sync_enabled,
        }
    }
}

/// Non-secret account mailbox telemetry persisted in `<vault_home>/account-sync-telemetry.json`
/// for `vault status` (`sync.status`). Never contains item IDs, titles, URLs, or secrets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultAccountSyncTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at_ms: Option<u64>,
    #[serde(default)]
    pub pending_count: usize,
    #[serde(default)]
    pub device_last_sync_ms: BTreeMap<String, u64>,
}

/// Sync route active for a peer device in `vault status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VaultSyncRoute {
    Direct,
    Account,
    Both,
    None,
}

/// Translates a typed vault/sync error code into plain, actionable English for the Devices panel.
///
/// Unknown codes are preserved verbatim so unexpected errors remain reportable.
#[must_use]
pub fn plain_sync_error(code: &str) -> String {
    match code.trim() {
        "DEVICE_REMOVED" => "Sync stopped: this vault removed that machine's device.".to_owned(),
        "HOST_VAULT_CHANGED" => "Sync stopped: that machine has a different vault now.".to_owned(),
        "HOST_UNAVAILABLE" => {
            "Machine is unreachable right now. Sync will resume when it reconnects.".to_owned()
        }
        "HOST_UNSUPPORTED" => {
            "That machine is running an older Ferryx version that does not support this sync step."
                .to_owned()
        }
        "REPAIR_REQUIRED" => {
            "This machine needs to be re-paired before vault sync can continue.".to_owned()
        }
        "PAIRED_HOST_STALE_GENERATION" => {
            "Pairing changed on that machine. Re-pair it to resume sync.".to_owned()
        }
        "TIMEOUT" => "Sync timed out waiting for that machine to respond.".to_owned(),
        "UNAUTHORIZED" | "POLICY_DENIED" => {
            "Sync was refused: this machine no longer has permission.".to_owned()
        }
        "SYNC_NEEDS_KEY" | "SYNC_KEY_CHANGED" => {
            "Account sync needs your recovery secret to unlock synced data.".to_owned()
        }
        "SYNC_NOT_SIGNED_IN" => {
            "Sign in to your Ferryx account to sync through the account mailbox.".to_owned()
        }
        "SYNC_OFFLINE" | "SYNC_NETWORK" => {
            "Account sync server is temporarily unreachable.".to_owned()
        }
        "SYNC_QUOTA_EXCEEDED" => {
            "Account sync storage is full. Free space or turn off account sync.".to_owned()
        }
        "POLICY_UNTRUSTED_SIGNER" => {
            "Refused a policy update signed by a removed or unrecognized device.".to_owned()
        }
        "POLICY_BAD_SIGNATURE" => {
            "Refused a policy update whose device signature could not be verified.".to_owned()
        }
        "BROKER_BUSY" | "VAULT_LOCKED" => {
            "Vault is busy with another operation. Try syncing again shortly.".to_owned()
        }
        "KEYCHAIN_UNAVAILABLE" => {
            "OS keychain is locked or unavailable on this machine.".to_owned()
        }
        "BATCH_TOO_LARGE" => "A vault item is too large to sync in one batch.".to_owned(),
        "DEVICE_NOT_APPROVED" | "SYNC_UNAUTHENTICATED" => {
            "This device is not approved by that machine's vault.".to_owned()
        }
        other => other.to_owned(),
    }
}

/// Per-device sync status row reported by `vault status` (`sync.status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultDeviceSyncStatus {
    pub device_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub last_sync: Option<u64>,
    pub route: VaultSyncRoute,
    pub pending_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain_error: Option<String>,
}

/// Full vault sync status snapshot across direct and account routes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultSyncStatusReport {
    pub account_sync_enabled: bool,
    pub rotation_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_rotation_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_last_sync: Option<u64>,
    pub account_pending_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_sync: Option<PolicySyncStatus>,
    pub devices: Vec<VaultDeviceSyncStatus>,
}

/// Resumable step of the unified machine-removal and key-rotation state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemovalRotationStep {
    PullAndMerge,
    RevokeLocally,
    VaultRekey,
    RotateSyncKey,
    ReuploadAll,
    Done,
}

/// Persisted journal of an in-progress unified machine removal (`<vault_home>/removal-rotation.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalRotationState {
    pub target_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_device_id: Option<String>,
    pub step: RemovalRotationStep,
    pub rotation_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_key_id: Option<String>,
    #[serde(default)]
    pub recovery_secret_changed: bool,
    #[serde(default)]
    pub rotated_items: Vec<(String, String)>,
    #[serde(default)]
    pub revoked_principals: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Outcome returned when initiating or resuming a unified machine removal across browser and vault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedRemovalOutcome {
    pub target_device_id: String,
    pub step: RemovalRotationStep,
    pub locally_revoked: bool,
    pub rotation_pending: bool,
    pub recovery_secret_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_recovery_secret: Option<String>,
    pub confirm_text: String,
    pub rotated_items: Vec<(String, String)>,
    pub revoked_principals: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Atomically writes serialized JSON to `path` with owner-only permissions on Unix.
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = path.with_extension(format!("json.tmp-{}-{seq}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&staged).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&staged, path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Loads `<vault_home>/account-sync.json`; returns default (`None` -> defaults ON with browser sync)
/// if absent or unreadable.
#[must_use]
pub fn load_account_sync_config(home: &Path) -> VaultAccountSyncConfig {
    let path = home.join(ACCOUNT_SYNC_CONFIG_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => VaultAccountSyncConfig::default(),
    }
}

/// Persists `<vault_home>/account-sync.json` atomically.
pub fn save_account_sync_config(
    home: &Path,
    config: &VaultAccountSyncConfig,
) -> Result<(), String> {
    write_json_atomic(&home.join(ACCOUNT_SYNC_CONFIG_FILE), config)
}

/// Loads `<vault_home>/account-sync-telemetry.json`.
#[must_use]
pub fn load_account_sync_telemetry(home: &Path) -> VaultAccountSyncTelemetry {
    let path = home.join(ACCOUNT_SYNC_TELEMETRY_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => VaultAccountSyncTelemetry::default(),
    }
}

/// Persists `<vault_home>/account-sync-telemetry.json` atomically.
pub fn save_account_sync_telemetry(
    home: &Path,
    telemetry: &VaultAccountSyncTelemetry,
) -> Result<(), String> {
    write_json_atomic(&home.join(ACCOUNT_SYNC_TELEMETRY_FILE), telemetry)
}

/// Loads any persisted resumable machine removal state from `<vault_home>/removal-rotation.json`.
#[must_use]
pub fn load_removal_state(home: &Path) -> Option<RemovalRotationState> {
    let path = home.join(REMOVAL_ROTATION_FILE);
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Persists `<vault_home>/removal-rotation.json` atomically.
pub fn save_removal_state(home: &Path, state: &RemovalRotationState) -> Result<(), String> {
    write_json_atomic(&home.join(REMOVAL_ROTATION_FILE), state)
}

/// Removes `<vault_home>/removal-rotation.json` once the removal & rotation completes.
pub fn clear_removal_state(home: &Path) -> Result<(), String> {
    let path = home.join(REMOVAL_ROTATION_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Summary of one direct paired-host sync peer passed into [`VaultAccountMailbox::status_report`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectDeviceStatus {
    pub host_id: String,
    pub display_label: String,
    pub device_id: Option<String>,
    pub online: bool,
    pub last_sync_at_ms: Option<u64>,
    pub pending_count: usize,
    pub last_error: Option<String>,
}

/// Typed refusal error codes (all audited).
pub const APPROVAL_NONCE_REPLAYED: &str = "APPROVAL_NONCE_REPLAYED";
pub const APPROVAL_WRONG_TARGET: &str = "APPROVAL_WRONG_TARGET";
pub const APPROVAL_DIGEST_MISMATCH: &str = "APPROVAL_DIGEST_MISMATCH";
pub const APPROVAL_SIGNER_REVOKED: &str = "APPROVAL_SIGNER_REVOKED";
pub const APPROVAL_EXPIRED: &str = "APPROVAL_EXPIRED";
pub const APPROVAL_SELF_SIGNED: &str = "APPROVAL_SELF_SIGNED";
pub const APPROVAL_ALREADY_DECIDED: &str = "APPROVAL_ALREADY_DECIDED";
pub const APPROVAL_ACTION_LOCAL_ONLY: &str = "APPROVAL_ACTION_LOCAL_ONLY";
pub const APPROVAL_FORBIDDEN_TRANSPORT: &str = "APPROVAL_FORBIDDEN_TRANSPORT";
pub const APPROVAL_SIGNATURE_INVALID: &str = "APPROVAL_SIGNATURE_INVALID";
pub const APPROVAL_NOT_FOUND: &str = "APPROVAL_NOT_FOUND";
pub const APPROVAL_INVALID_REQUEST: &str = "APPROVAL_INVALID_REQUEST";
pub const APPROVAL_INTERPRETER_REFUSED: &str = "APPROVAL_INTERPRETER_REFUSED";
pub const APPROVAL_INVALID_TTL: &str = "APPROVAL_INVALID_TTL";
pub const APPROVAL_PRESENCE_DENIED: &str = "APPROVAL_PRESENCE_DENIED";

/// Typed errors for remote approval verification and dispatch. Never carry secrets.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RemoteApprovalError {
    #[error("remote approval nonce has already been used")]
    NonceReplayed,
    #[error("remote approval target device id does not match this machine")]
    WrongTarget,
    #[error("remote approval request digest does not match the stored pending request")]
    DigestMismatch,
    #[error("remote approval signer is unknown or revoked")]
    SignerRevoked,
    #[error("remote approval attestation has expired")]
    Expired,
    #[error("remote approval attestation signed by the target itself is refused")]
    SelfSigned,
    #[error("remote approval has already been decided")]
    AlreadyDecided,
    #[error("action {0:?} stays local-only and cannot be remotely attested")]
    ActionLocalOnly(String),
    #[error("remote approval is forbidden on this transport or grant scope")]
    ForbiddenTransport,
    #[error("remote approval Ed25519 signature is invalid")]
    SignatureInvalid,
    #[error("pending remote approval not found")]
    NotFound,
    #[error("invalid remote approval request: {0}")]
    InvalidRequest(String),
    #[error("interpreter execution was not explicitly approved")]
    InterpreterRefused,
    #[error("invalid approval TTL")]
    InvalidTtl,
    #[error("local user presence was not confirmed: {0}")]
    PresenceDenied(String),
    #[error("vault broker is unavailable")]
    BrokerUnavailable,
    #[error("paired host transport failed: {0}")]
    Transport(String),
}

impl RemoteApprovalError {
    /// Stable wire error code surfaced on HTTP, daemon IPC, and audit records.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NonceReplayed => APPROVAL_NONCE_REPLAYED,
            Self::WrongTarget => APPROVAL_WRONG_TARGET,
            Self::DigestMismatch => APPROVAL_DIGEST_MISMATCH,
            Self::SignerRevoked => APPROVAL_SIGNER_REVOKED,
            Self::Expired => APPROVAL_EXPIRED,
            Self::SelfSigned => APPROVAL_SELF_SIGNED,
            Self::AlreadyDecided => APPROVAL_ALREADY_DECIDED,
            Self::ActionLocalOnly(_) => APPROVAL_ACTION_LOCAL_ONLY,
            Self::ForbiddenTransport => APPROVAL_FORBIDDEN_TRANSPORT,
            Self::SignatureInvalid => APPROVAL_SIGNATURE_INVALID,
            Self::NotFound => APPROVAL_NOT_FOUND,
            Self::InvalidRequest(_) => APPROVAL_INVALID_REQUEST,
            Self::InterpreterRefused => APPROVAL_INTERPRETER_REFUSED,
            Self::InvalidTtl => APPROVAL_INVALID_TTL,
            Self::PresenceDenied(_) => APPROVAL_PRESENCE_DENIED,
            Self::BrokerUnavailable => "BROKER_UNAVAILABLE",
            Self::Transport(_) => "HOST_UNAVAILABLE",
        }
    }

    /// HTTP status code returned by `/api/v1/vault/approvals/{approval_id}/decide`.
    #[must_use]
    pub const fn http_status_u16(&self) -> u16 {
        match self {
            Self::ForbiddenTransport
            | Self::ActionLocalOnly(_)
            | Self::SelfSigned
            | Self::SignerRevoked
            | Self::SignatureInvalid
            | Self::WrongTarget
            | Self::DigestMismatch
            | Self::PresenceDenied(_) => 403,
            Self::NonceReplayed | Self::AlreadyDecided => 409,
            Self::Expired => 410,
            Self::NotFound => 404,
            Self::InvalidRequest(_) | Self::InterpreterRefused | Self::InvalidTtl => 400,
            Self::BrokerUnavailable | Self::Transport(_) => 503,
        }
    }
}

impl From<RemoteApprovalError> for OwnerError {
    fn from(error: RemoteApprovalError) -> Self {
        Self::Ipc(IpcError::new(
            IpcErrorCode::from_code_str(error.code()),
            error.to_string(),
        ))
    }
}

/// Returns `true` for operations that MUST remain strictly local-only and NEVER accept remote

/// Lookup seam resolving an active, unrevoked enrolled vault device's Ed25519 verifying key.
///
/// In production (and broker-backed tests), [`RemoteApprovalService`] queries the live broker's
/// enrolled device store directly. Pure unit tests without a broker may install a custom verifier.
pub trait VaultDeviceVerifier: Send + Sync + 'static {
    fn active_device_ed25519_pub(
        &self,
        device_id: &str,
    ) -> Result<Option<[u8; 32]>, RemoteApprovalError>;
}
