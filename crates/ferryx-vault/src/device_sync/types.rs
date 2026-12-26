//! Wire types, error codes, and shared helpers for `vaultSyncV1`.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use keyferryx_core::audit::{Audit, Record, WriterGuard};
use keyferryx_core::identity::{DeviceId, Identity};
use keyferryx_core::presence::{Presence, PresenceMethod};
use keyferryx_core::store::{ItemId, UnixSeconds};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Capability advertised by a host that speaks the device-sync protocol.
pub const VAULT_SYNC_CAPABILITY: &str = "vaultSyncV1";
/// Capability advertised by a host that supports causal multi-value merge and sealed tombstones.
pub const VAULT_CAUSAL_CAPABILITY: &str = "vaultCausalV1";
/// Enrolled devices, including the owning device and revoked records.
pub const MAX_DEVICES: usize = 10;
/// Distinct item ids a full vault may contain.
pub const MAX_SYNC_ITEMS: usize = 5_000;
/// Maximum serialized size of one `VaultSyncV1` batch.
pub const MAX_SYNC_BATCH_BYTES: usize = 1_048_576;
/// Audit principal for owner-driven device operations.
pub const OWNER_PRINCIPAL: &str = "owner";
/// Metadata key holding the pending join request; it contains no secret material.
pub const PENDING_JOIN_KEY: &str = "vault.pending_join";
/// Metadata key tracking distinct item ids written through sync, including tombstones.
pub const SYNC_ITEM_INDEX_KEY: &str = "vault.sync_item_ids";
/// Metadata key prefix holding the writer's record signature for an item received through sync.
///
/// The store keeps the writer id of a relayed row but not the writer's signature, and a relay
/// cannot re-sign a record it did not author. Keeping the signature beside the row is what lets
/// this device forward a peer's record to a third device unchanged.
pub const SYNC_SIGNATURE_KEY_PREFIX: &str = "vault.sync_signature:";
/// Metadata key tracking item ids with parked undecryptable sync records.
pub const PARKED_ITEM_INDEX_KEY: &str = "vault.parked_item_ids";
/// Metadata key prefix storing parked undecryptable sync records for an item id.
pub const PARKED_RECORD_KEY_PREFIX: &str = "vault.parked_sync_record:";
/// Metadata key binding each enrolled device to the broker principals issued to it.
pub const DEVICE_PRINCIPALS_KEY: &str = "vault.device_principals";
/// Metadata key storing signed capability lists received from enrolled peers.
pub const DEVICE_CAPABILITIES_KEY: &str = "vault.device_capabilities";

/// Sorted capability list advertised by this build inside signed causal device introductions.
#[must_use]
pub fn local_vault_capabilities() -> Vec<String> {
    vec![
        VAULT_CAUSAL_CAPABILITY.to_owned(),
        VAULT_SYNC_CAPABILITY.to_owned(),
    ]
}

/// Canonical broker principal of an enrolled device.
///
/// Removal always revokes this string: `device_principals` includes it even when the binding index
/// holds no entry, which is how a device enrolled before that index existed is still revoked.
/// A capability minted for a device under any other name must be recorded with
/// `bind_device_principal`; a lease issued to an unrecorded principal is invisible to removal and
/// outlives the device, which is the phantom-principal bug.
#[must_use]
pub fn device_principal(device_id: &str) -> String {
    format!("device:{device_id}")
}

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

    pub fn validate(&self) -> Result<[u8; 32], DeviceSyncError> {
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
/// The digest is reduced modulo 1,000,000, so the 48,576 codes below `1_048_576 % 1_000_000`
/// carry one extra digest value and are marginally more likely. The bias is far below the
/// security margin of a 6-digit comparison and is not corrected, because correcting it would
/// change every previously displayed code for the same inputs.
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

/// Digits-only form of a SAS, so `123-456` and `123456` compare equal while a different code does
/// not. Comparison happens on this form because the formatting is a display detail, not evidence.
#[must_use]
pub fn normalize_sas(code: &str) -> String {
    code.chars().filter(char::is_ascii_digit).collect()
}

/// Derives the code a *joining* device must display, from its own join request and the host's
/// published public keys.
///
/// The joiner holds its own keys and chose the nonce; the host keys arrive in the join response.
/// Nothing secret crosses the wire, and neither side needs the other's code: both compute the
/// same digits from the same public inputs. A host that returned its own `sasCode` instead would
/// make the comparison an echo, which is exactly what this helper exists to avoid.
///
/// # Errors
/// Returns [`DeviceSyncError::InvalidRecord`] when the nonce or either key pair is malformed.
pub fn joiner_sas_code(
    join: &VaultDeviceJoinV1,
    host_pubkeys: &DevicePubkeys,
) -> Result<String, DeviceSyncError> {
    let nonce = decode_b64(&join.session_nonce_b64)?;
    compute_sas_code(&join.pubkeys(), host_pubkeys, &nonce)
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
/// recipient set; the clear fields are routing metadata only and never reveal whether an item has
/// multiple concurrent versions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncItemRecord {
    pub id: String,
    pub version: i64,
    pub updated_at: i64,
    pub deleted: bool,
    pub blob_b64: String,
    pub writer_device_id: String,
    /// Ed25519 signature of `writer_device_id` over the keyferryx record preimage. It travels
    /// verbatim across relay hops; the receiving store refuses a record it does not verify.
    #[serde(default)]
    pub signature_b64: String,
    /// Optional age-encrypted causal tombstone payload (`SealedTombstone`), present only for
    /// deleted rows sent to peers that support `vaultCausalV1`. Omitted when `None` so older
    /// builds with `deny_unknown_fields` receive the exact legacy wire shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstone_blob_b64: Option<String>,
    /// Separate Ed25519 signature by `writer_device_id` over the tombstone preimage. Required
    /// whenever `tombstone_blob_b64` is `Some`; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstone_signature_b64: Option<String>,
}

impl SyncItemRecord {
    /// Strips any sealed tombstone payload and its signature so the record matches the legacy
    /// wire shape while keeping [`Self::signature_b64`] valid.
    pub fn strip_tombstone(&mut self) {
        self.tombstone_blob_b64 = None;
        self.tombstone_signature_b64 = None;
    }
}

/// One additive sync message. Batches carry an opaque sender id, never a key or a plaintext.
///
/// `signature_b64` is the sender's Ed25519 signature over [`SignedBatchBody`], made with the key
/// whose public half was enrolled in `devices.ed25519_pub`. It is mandatory on the receiving
/// side: an absent or unparsable signature is refused, so a sender id alone authorizes nothing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultSyncV1 {
    pub sender_device_id: String,
    pub batch_index: usize,
    pub total_batches: usize,
    pub items: Vec<SyncItemRecord>,
    #[serde(default)]
    pub signature_b64: String,
}

/// The exact bytes a sync batch signs.
///
/// Batch counters are excluded: they are pure transport framing that a relay may re-stamp, and
/// binding them would make a legitimately relayed batch unverifiable. Item records are included
/// whole, so no field of a signed record can be altered without breaking the signature.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignedBatchBody<'a> {
    sender_device_id: &'a str,
    items: &'a [SyncItemRecord],
}

impl VaultSyncV1 {
    fn signed_bytes(&self) -> Result<Vec<u8>, DeviceSyncError> {
        serde_json::to_vec(&SignedBatchBody {
            sender_device_id: &self.sender_device_id,
            items: &self.items,
        })
        .map_err(|_| DeviceSyncError::InvalidRecord)
    }

    /// Signs this batch with the local device key. Callers must set `sender_device_id` to the
    /// signing device's own id, or the batch will not verify anywhere.
    ///
    /// # Errors
    /// Returns [`DeviceSyncError::InvalidRecord`] when the body cannot be serialized.
    pub fn sign(&mut self, identity: &Identity) -> Result<(), DeviceSyncError> {
        let signature = identity.sign(&self.signed_bytes()?);
        self.signature_b64 = BASE64.encode(signature.to_bytes());
        Ok(())
    }

    /// Verifies this batch against one enrolled device's Ed25519 public key.
    ///
    /// # Errors
    /// Returns [`DeviceSyncError::SignatureInvalid`] for a missing, malformed or wrong
    /// signature. This is the only gate that proves the sender authored these records.
    pub fn verify(&self, ed25519_pub: &[u8; 32]) -> Result<(), DeviceSyncError> {
        let verifying =
            VerifyingKey::from_bytes(ed25519_pub).map_err(|_| DeviceSyncError::SignatureInvalid)?;
        let raw = decode_b64(&self.signature_b64)?;
        let signature =
            Signature::from_slice(&raw).map_err(|_| DeviceSyncError::SignatureInvalid)?;
        verifying
            .verify(&self.signed_bytes()?, &signature)
            .map_err(|_| DeviceSyncError::SignatureInvalid)
    }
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
    /// The code the approver confirmed does not match the one derived from the pending join.
    /// Distinct from [`Self::SasNotConfirmed`]: nothing was dismissed, the two screens
    /// disagreed, which is the signal that a relay may have substituted a join request.
    SasMismatch,
    DeviceLimitReached,
    DeviceNotApproved,
    SignatureInvalid,
    PresenceDenied,
    BatchTooLarge,
    ItemLimitReached,
    InvalidRecord,
    NoPendingJoin,
    /// Another device's join is already waiting for the user's decision. Replacing it would
    /// change the code under a prompt the user is already looking at.
    JoinPending,
    Store,
    Audit,
}

impl DeviceSyncError {
    /// Stable wire code; no error carries a key or plaintext.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::SasNotConfirmed => "SAS_NOT_CONFIRMED",
            Self::SasMismatch => "SAS_MISMATCH",
            Self::DeviceLimitReached => "DEVICE_LIMIT_REACHED",
            Self::DeviceNotApproved => "DEVICE_NOT_APPROVED",
            Self::SignatureInvalid => "SYNC_SIGNATURE_INVALID",
            Self::PresenceDenied => "PRESENCE_DENIED",
            Self::BatchTooLarge => "SYNC_BATCH_TOO_LARGE",
            Self::ItemLimitReached => "SYNC_ITEM_LIMIT",
            Self::InvalidRecord => "INVALID_SYNC_RECORD",
            Self::NoPendingJoin => "NO_PENDING_JOIN",
            Self::JoinPending => "JOIN_PENDING",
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
    /// Every broker principal revoked for this device, sorted. It always contains the
    /// canonical `device:<id>` — even for a device enrolled before the binding index existed —
    /// so an empty list never means "nothing was revoked"; recorded mint names appear here too.
    #[serde(default)]
    pub revoked_principals: Vec<String>,
}

/// Result of a merge, used by callers to drive follow-up rekey after receiving new blobs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeResult {
    pub written: usize,
    /// Records the store refused because their writer is not an active device here or the
    /// writer signature did not verify. They are left out rather than failing the batch, so one
    /// record from a device this vault revoked cannot stop every later sync with the sender.
    #[serde(default)]
    pub skipped: usize,
}

/// One device row as an enrolled peer knows it. Public keys only.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IntroducedDevice {
    pub device_id: String,
    pub x25519_recipient: String,
    pub ed25519_pub_b64: String,
    pub name: String,
    pub revoked: bool,
    /// Optional capabilities known for this device. Sent only to peers that advertise
    /// `vaultCausalV1`; omitted when `None` so older builds with `deny_unknown_fields` accept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
}

/// An enrolled device's signed view of the device registry (`vaultSyncV1` device introduction).
///
/// Enrollment links two devices; introduction is what turns those links into one device set, so
/// a record written on one machine is sealed to, and accepted by, every other machine. The
/// receiver applies it only when `sender_device_id` is an active device in its own registry and
/// the signature verifies against that row's key, which is the same trust a sync batch needs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VaultDeviceIntroV1 {
    pub sender_device_id: String,
    pub devices: Vec<IntroducedDevice>,
    #[serde(default)]
    pub signature_b64: String,
    /// Signed capability list of `sender_device_id`, covered by `signature_b64`. Sent only to
    /// peers that advertise `vaultCausalV1`; omitted when `None` so older builds with
    /// `deny_unknown_fields` deserialize the exact legacy shape and signature preimage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignedIntroBody<'a> {
    domain: &'static str,
    sender_device_id: &'a str,
    devices: &'a [IntroducedDevice],
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<&'a [String]>,
}

impl VaultDeviceIntroV1 {
    fn signed_bytes(&self) -> Result<Vec<u8>, DeviceSyncError> {
        serde_json::to_vec(&SignedIntroBody {
            domain: "ferryx-vault-device-intro-v1",
            sender_device_id: &self.sender_device_id,
            devices: &self.devices,
            capabilities: self.capabilities.as_deref(),
        })
        .map_err(|_| DeviceSyncError::InvalidRecord)
    }

    /// Signs the introduction with the local device key.
    ///
    /// # Errors
    /// Returns [`DeviceSyncError::InvalidRecord`] when the body cannot be serialized.
    pub fn sign(&mut self, identity: &Identity) -> Result<(), DeviceSyncError> {
        let signature = identity.sign(&self.signed_bytes()?);
        self.signature_b64 = BASE64.encode(signature.to_bytes());
        Ok(())
    }

    /// Verifies the introduction against the sender's enrolled Ed25519 key.
    ///
    /// # Errors
    /// Returns [`DeviceSyncError::SignatureInvalid`] for a missing, malformed or wrong signature.
    pub fn verify(&self, ed25519_pub: &[u8; 32]) -> Result<(), DeviceSyncError> {
        let verifying =
            VerifyingKey::from_bytes(ed25519_pub).map_err(|_| DeviceSyncError::SignatureInvalid)?;
        let raw = decode_b64(&self.signature_b64)?;
        let signature =
            Signature::from_slice(&raw).map_err(|_| DeviceSyncError::SignatureInvalid)?;
        verifying
            .verify(&self.signed_bytes()?, &signature)
            .map_err(|_| DeviceSyncError::SignatureInvalid)
    }
}

/// Result of applying an introduction: how many rows were added or revoked here.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntroductionResult {
    pub added: usize,
    pub revoked: usize,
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
pub trait AuditSink {
    fn append(&self, record: &Record) -> Result<(), DeviceSyncError>;
}

pub struct DirectAuditSink<'a> {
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

pub fn decode_b64(value: &str) -> Result<Vec<u8>, DeviceSyncError> {
    BASE64
        .decode(value)
        .map_err(|_| DeviceSyncError::InvalidRecord)
}

pub fn parse_device_id(value: &str) -> Result<DeviceId, DeviceSyncError> {
    value.parse().map_err(|_| DeviceSyncError::InvalidRecord)
}

pub fn parse_item_id(value: &str) -> Result<ItemId, DeviceSyncError> {
    ItemId::try_from(value.to_owned()).map_err(|_| DeviceSyncError::InvalidRecord)
}

pub fn now_seconds() -> UnixSeconds {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    UnixSeconds::new(i64::try_from(seconds).unwrap_or(i64::MAX))
}

pub const fn method_name(method: PresenceMethod) -> &'static str {
    match method {
        PresenceMethod::LocalAuthentication => "local_authentication",
        PresenceMethod::WindowsHello => "windows_hello",
        PresenceMethod::Polkit => "polkit",
        PresenceMethod::Scripted => "scripted",
        PresenceMethod::RemoteAttested => "remote_attested",
    }
}
