//! Wire types, error codes, and shared helpers for `vaultSyncV1`.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use keyferryx_core::audit::{Audit, Record, WriterGuard};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::presence::{Presence, PresenceMethod};
use keyferryx_core::store::{ItemId, UnixSeconds};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Capability advertised by a host that speaks the device-sync protocol.
pub const VAULT_SYNC_CAPABILITY: &str = "vaultSyncV1";
/// Enrolled devices, including the owning device and revoked records.
pub const MAX_DEVICES: usize = 10;
/// Distinct item ids a full vault may contain.
pub const MAX_SYNC_ITEMS: usize = 5_000;
/// Maximum serialized size of one `VaultSyncV1` batch.
pub const MAX_SYNC_BATCH_BYTES: usize = 1_048_576;
/// Audit principal for owner-driven device operations.
pub(crate) const OWNER_PRINCIPAL: &str = "owner";
/// Metadata key holding the pending join request; it contains no secret material.
pub(crate) const PENDING_JOIN_KEY: &str = "vault.pending_join";
/// Metadata key tracking distinct item ids written through sync, including tombstones.
pub(crate) const SYNC_ITEM_INDEX_KEY: &str = "vault.sync_item_ids";

/// Typed public keys of one device used to derive the enrollment SAS.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevicePubkeys {
    pub x25519_recipient: String,
    pub ed25519_pub_b64: String,
}

impl DevicePubkeys {
    /// Extracts the X25519 age recipient and Ed25519 verifying key of an identity.
    #[must_use]
    pub fn from_identity(identity: &Identity) -> Self {
        Self {
            x25519_recipient: identity.recipient().to_string(),
            ed25519_pub_b64: BASE64.encode(identity.verifying_key().to_bytes()),
        }
    }

    pub(crate) fn validate(&self) -> Result<[u8; 32], DeviceSyncError> {
        let _recipient: age::x25519::Recipient = self
            .x25519_recipient
            .parse()
            .map_err(|_| DeviceSyncError::InvalidRecord)?;
        <[u8; 32]>::try_from(decode_b64(&self.ed25519_pub_b64)?)
            .map_err(|_| DeviceSyncError::InvalidRecord)
    }
}

/// Derives the six-digit SAS from both devices' public keys and the session nonce.
///
/// The domain separator keeps the code distinct from other SHA-256 uses in the protocol.
/// A one-bit change to any input changes the digest with overwhelming probability.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] when either public key pair is malformed.
pub fn compute_sas_code(
    join_pubkeys: &DevicePubkeys,
    existing_pubkeys: &DevicePubkeys,
    session_nonce: &[u8],
) -> Result<String, DeviceSyncError> {
    let join_ed = decode_b64(&join_pubkeys.ed25519_pub_b64)?;
    let existing_ed = decode_b64(&existing_pubkeys.ed25519_pub_b64)?;
    let mut hash = Sha256::new();
    hash.update(b"ferryx-vault-sas-v1\0");
    hash.update(join_pubkeys.x25519_recipient.as_bytes());
    hash.update(&join_ed);
    hash.update(existing_pubkeys.x25519_recipient.as_bytes());
    hash.update(&existing_ed);
    hash.update(session_nonce);
    let digest = hash.finalize();
    let bits = u32::from_be_bytes([digest[0], digest[1], digest[2], 0]) >> 12;
    let code = bits % 1_000_000;
    Ok(format!("{:03}-{:03}", code / 1000, code % 1000))
}

/// Public identity advertised by a device that asks to join the vault.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultDeviceJoinV1 {
    pub device_id: String,
    pub x25519_recipient: String,
    pub ed25519_pub_b64: String,
    pub name: String,
    pub session_nonce_b64: String,
}

impl VaultDeviceJoinV1 {
    /// Extracts the typed public key pair carried by this join request.
    #[must_use]
    pub fn pubkeys(&self) -> DevicePubkeys {
        DevicePubkeys {
            x25519_recipient: self.x25519_recipient.clone(),
            ed25519_pub_b64: self.ed25519_pub_b64.clone(),
        }
    }
}

/// One encrypted item in a sync batch. `blob_b64` is an age ciphertext for the current
/// recipient set; the clear fields are routing metadata only.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncItemRecord {
    pub id: String,
    pub version: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub blob_b64: String,
    pub writer_device_id: String,
}

/// One additive sync message. Batches carry an opaque sender id, never a key or a plaintext.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultSyncV1 {
    pub sender_device_id: String,
    pub batch_index: usize,
    pub total_batches: usize,
    pub items: Vec<SyncItemRecord>,
}

/// A pending join together with the code both devices must display and confirm.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingDeviceJoin {
    pub join: VaultDeviceJoinV1,
    pub sas_code: String,
}

/// Stable, non-secret errors surfaced over IPC and asserted by tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceSyncError {
    SasNotConfirmed,
    DeviceLimitReached,
    DeviceNotApproved,
    PresenceDenied,
    BatchTooLarge,
    ItemLimitReached,
    InvalidRecord,
    NoPendingJoin,
    Store,
    Audit,
}

impl DeviceSyncError {
    /// Stable wire code; no error carries a key or plaintext.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::SasNotConfirmed => "SAS_NOT_CONFIRMED",
            Self::DeviceLimitReached => "DEVICE_LIMIT_REACHED",
            Self::DeviceNotApproved => "DEVICE_NOT_APPROVED",
            Self::PresenceDenied => "PRESENCE_DENIED",
            Self::BatchTooLarge => "SYNC_BATCH_TOO_LARGE",
            Self::ItemLimitReached => "SYNC_ITEM_LIMIT",
            Self::InvalidRecord => "INVALID_SYNC_RECORD",
            Self::NoPendingJoin => "NO_PENDING_JOIN",
            Self::Store => "VAULT_STORE_ERROR",
            Self::Audit => "VAULT_AUDIT_ERROR",
        }
    }
}

/// Result of an enrollment: SAS for display and one or more encrypted batches.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentResult {
    pub sas_code: String,
    pub batches: Vec<VaultSyncV1>,
}

/// Result of removing a device: every live item whose old blob was sealed to it must be
/// rotated, because that device may still decrypt the copy it already received.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalResult {
    pub rotated_items: Vec<(String, String)>,
}

/// Result of a merge, used by callers to drive follow-up rekey after receiving new blobs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeResult {
    pub written: usize,
}

/// Owner inputs that belong to the broker process and never cross the wire.
pub struct SyncContext<'a> {
    pub home: &'a Path,
    pub identity: &'a Identity,
    pub presence: &'a dyn Presence,
    pub presence_timeout: Duration,
}

/// Internal seam allowing both direct `(&Audit, &WriterGuard)` callers and the live broker's
/// `owner_ipc` dispatcher to append signed audit records under the single writer lock.
pub(crate) trait AuditSink {
    fn append(&self, record: &Record) -> Result<(), DeviceSyncError>;
}

pub(crate) struct DirectAuditSink<'a> {
    pub audit: &'a Audit,
    pub guard: &'a WriterGuard,
}

impl AuditSink for DirectAuditSink<'_> {
    fn append(&self, record: &Record) -> Result<(), DeviceSyncError> {
        self.audit
            .append(self.guard, record)
            .map_err(|_| DeviceSyncError::Audit)
    }
}

pub(crate) fn decode_b64(value: &str) -> Result<Vec<u8>, DeviceSyncError> {
    BASE64
        .decode(value)
        .map_err(|_| DeviceSyncError::InvalidRecord)
}

pub(crate) fn parse_device_id(value: &str) -> Result<DeviceId, DeviceSyncError> {
    value.parse().map_err(|_| DeviceSyncError::InvalidRecord)
}

pub(crate) fn parse_item_id(value: &str) -> Result<ItemId, DeviceSyncError> {
    ItemId::try_from(value.to_owned()).map_err(|_| DeviceSyncError::InvalidRecord)
}

pub(crate) fn now_seconds() -> UnixSeconds {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UnixSeconds::new(i64::try_from(seconds).unwrap_or(i64::MAX))
}

pub(crate) const fn method_name(method: PresenceMethod) -> &'static str {
    match method {
        PresenceMethod::LocalAuthentication => "local_authentication",
        PresenceMethod::WindowsHello => "windows_hello",
        PresenceMethod::Polkit => "polkit",
        PresenceMethod::Scripted => "scripted",
    }
}
