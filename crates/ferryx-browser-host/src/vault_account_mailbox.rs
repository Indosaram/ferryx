//! Encrypted account mailbox transport for vault sync (`collection = "vault"`).
//!
//! Complements the direct 20 s paired-host exchange (`vault::auto_sync`) so machines do not need
//! to be online at the same time:
//!
//! * **Double sealing & blind record IDs**: Each signed `SyncItemRecord` (already age-sealed to
//!   active vault devices and Ed25519-signed by its writer) and signed `VaultDeviceIntroV1` is
//!   wrapped in a [`VaultMailboxEnvelope`] and encrypted again with the account's `SyncKey`
//!   (`XChaCha20-Poly1305` bound to `("vault", record_id, server_version)` as AAD). Record IDs are
//!   domain-separated `HMAC-SHA256(sync_key, ...)` tags so the account server sees neither item
//!   IDs, device IDs, item versions, titles, nor secrets.
//! * **Chunking (> 64 KiB)**: Items whose serialized envelope exceeds
//!   [`VAULT_INLINE_ENVELOPE_MAX_BYTES`] are split into immutable content-addressed sealed chunks
//!   written ahead of a single manifest record at the item's blind record ID and verified by
//!   SHA-256 on reassembly.
//! * **Recipient self-healing & parking**: Each item/manifest envelope lists `recipientDeviceIds`
//!   inside the outer ciphertext. A device that can decrypt an item re-seals it whenever an active
//!   enrolled device is missing (or a revoked device is still listed). A device that cannot
//!   decrypt a pulled record parks it via Todo 7's parked-record mechanism and never overwrites it.
//! * **Resumable unified machine removal**: Removing a machine executes one persisted, crash-safe
//!   5-step state machine (`PullAndMerge -> RevokeLocally -> VaultRekey -> RotateSyncKey ->
//!   ReuploadAll -> Done`) covering both vault and browser sync. When the server is down, local
//!   revocation and vault rekey finish immediately while `rotationPending` is surfaced and retried
//!   automatically once the server returns. Before sealing any rotated sync key, all known
//!   revocations are applied so a revoked device is never a recipient.
//! * **Privacy invariants**: Plaintext items, titles, private keys, and audit logs are never
//!   uploaded. Owner policy uploads only through the extensible Todo 16 [`VaultPolicyHook`] slot.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use hmac::{Hmac, Mac};
use keyferryx_core::audit::{Audit, Record, WriterGuard, WriterLock};
use keyferryx_core::identity::Identity;
use keyferryx_core::presence::Presence;
use keyferryx_core::service::broker::DEFAULT_PRESENCE_TIMEOUT;
use keyferryx_core::store::{ItemId, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use ferryx_remote_core::browser_sync::{SyncWrite, SyncWriteBatch, VAULT_COLLECTION};
pub use ferryx_vault::account_mailbox_state::{
    clear_removal_state, load_account_sync_config, load_account_sync_telemetry, load_removal_state,
    plain_sync_error, save_account_sync_config, save_account_sync_telemetry, save_removal_state,
    DirectDeviceStatus, RemovalRotationState, RemovalRotationStep, SealedVaultPolicyRecord,
    UnifiedRemovalOutcome, VaultAccountSyncConfig, VaultAccountSyncTelemetry,
    VaultDeviceSyncStatus, VaultPolicyHook, VaultSyncRoute, VaultSyncStatusReport,
    ACCOUNT_SYNC_CONFIG_FILE, ACCOUNT_SYNC_TELEMETRY_FILE, REMOVAL_ROTATION_FILE,
    REMOVE_MACHINE_CONFIRM_TEXT,
};

use crate::browser::sync::crypto::{open_record, seal_record, SyncKey};
use crate::browser::sync::engine;
use crate::browser::sync::keys;
use crate::browser::sync::model::{SharedBrowserState, SharedSyncBatch, KEYS};
use crate::browser::sync::state::SyncConfig;
use crate::browser::sync::transport::{SyncServer, WriteFailure};
use crate::browser::sync::{
    DaemonSyncMeta, DaemonSyncMirrorEntry, SharedSyncBackend, SyncContext, SyncError,
};

use ferryx_vault::broker_host::VaultBrokerSlot;
use ferryx_vault::browser_sync_keys::{seal_for_devices, SealedSyncKey};
use ferryx_vault::device_sync::{
    active_device_ids, apply_device_introduction_with_lock,
    apply_sync_item_records_with_lock_and_sink, build_device_introduction_for_peer,
    collect_sync_item_records_with_lock, open_authorized_store, parked_item_ids,
    rekey_store_to_active_devices_with_lock, revoke_device_only_with_lock, AuditSink,
    DeviceSyncError, SyncItemRecord, VaultDeviceIntroV1,
};
use ferryx_vault::owner_ipc::{self, BrokerAuditSink};
use ferryx_vault::policy_sync;
use ferryx_vault::store_lock::{self, VaultStoreLockGuard};

/// Envelope schema version.
pub const VAULT_MAILBOX_ENVELOPE_VERSION: u8 = 1;
/// Tag identifying the singleton sealed owner policy record (extensible hook for Todo 16).
pub const VAULT_POLICY_RECORD_TAG: &str = "policy";
/// Plaintext chunk size when splitting items above the 64 KiB server cap.
/// 36 KiB raw -> 48 KiB base64 -> ~49.5 KiB after JSON + AEAD overhead (< 64 KiB cap).
pub const VAULT_CHUNK_PLAINTEXT_BYTES: usize = 36 * 1024;
/// Maximum serialized JSON byte length of an inline item envelope before chunking.
/// Leaves > 8 KiB headroom below the account server's `MAX_RECORD_BYTES = 64 * 1024`.
pub const VAULT_INLINE_ENVELOPE_MAX_BYTES: usize = 56 * 1024;
/// Upper bound on chunks referenced by a single manifest (~18 MiB serialized item).
pub const MAX_MANIFEST_CHUNKS: usize = 512;

/// Vault-home file staging incomplete multi-chunk manifests across feed pages or restarts.
const STAGED_CHUNKS_FILE: &str = "mailbox-chunks.json";

/// Store metadata key holding the consolidated map of `item_id -> RecordedRecipients` so
/// unmodified relayed items preserve exact byte-for-byte envelope hashes across restarts without
/// per-item autocommit `meta` writes.
const MAILBOX_RECIPIENTS_MAP_KEY: &str = "vault.mailbox_recipients_v1";

/// Legacy per-item metadata key prefix (read-only fallback for pre-upgrade stores).
const MAILBOX_RECIPIENTS_KEY_PREFIX: &str = "vault.mailbox_recipients:";

const ITEM_ID_HMAC_DOMAIN: &[u8] = b"ferryx-vault-item-id-v1\0";
const DEVICE_ID_HMAC_DOMAIN: &[u8] = b"ferryx-vault-device-id-v1\0device\0";
const CHUNK_ID_HMAC_DOMAIN: &[u8] = b"ferryx-vault-chunk-id-v1\0chunk\0";
const POLICY_ID_HMAC_DOMAIN: &[u8] = b"ferryx-vault-policy-id-v1\0policy\0";

const HEX: &[u8; 16] = b"0123456789abcdef";
const FEED_PAGE: usize = 500;
const AUDIT_ROTATION_BYTES: u64 = 1_048_576;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_envelope_version() -> u8 {
    VAULT_MAILBOX_ENVELOPE_VERSION
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(*byte >> 4)] as char);
        out.push(HEX[usize::from(*byte & 0x0f)] as char);
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    encode_hex(&Sha256::digest(bytes))
}

fn hmac_hex(key: &SyncKey, parts: &[&[u8]]) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key.bytes())
        .expect("HMAC-SHA256 accepts any 32-byte key");
    for part in parts {
        mac.update(part);
    }
    encode_hex(&mac.finalize().into_bytes())
}

fn now_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Blind account-server record id for a vault item: `HMAC-SHA256(sync_key, domain || itemId)`.
#[must_use]
pub fn vault_item_record_id(key: &SyncKey, item_id: &str) -> String {
    hmac_hex(key, &[ITEM_ID_HMAC_DOMAIN, item_id.as_bytes()])
}

/// Blind account-server record id for a device's signed introduction:
/// `HMAC-SHA256(sync_key, domain || "device" || deviceId)`.
#[must_use]
pub fn vault_device_record_id(key: &SyncKey, device_id: &str) -> String {
    hmac_hex(key, &[DEVICE_ID_HMAC_DOMAIN, device_id.as_bytes()])
}

/// Blind content-addressed server record id for one chunk of an oversized (> 64 KiB) vault item.
#[must_use]
pub fn vault_chunk_record_id(
    key: &SyncKey,
    item_id: &str,
    content_sha256: &str,
    chunk_index: u32,
) -> String {
    let idx = chunk_index.to_be_bytes();
    hmac_hex(
        key,
        &[
            CHUNK_ID_HMAC_DOMAIN,
            item_id.as_bytes(),
            b"\0",
            content_sha256.as_bytes(),
            b"\0",
            &idx,
        ],
    )
}

/// Blind server record id for the singleton sealed owner policy record (Todo 16 hook).
#[must_use]
pub fn vault_policy_record_id(key: &SyncKey) -> String {
    hmac_hex(
        key,
        &[POLICY_ID_HMAC_DOMAIN, VAULT_POLICY_RECORD_TAG.as_bytes()],
    )
}

/// `recipient_device_ids` lives strictly inside this encrypted envelope — never in clear server
/// columns — so a peer that can read an item can detect when a newly enrolled active device is
/// missing from the recipient list and re-seal the item for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VaultMailboxEnvelope {
    /// Inline encrypted vault item (`SyncItemRecord`, serialized <= 56 KiB).
    #[serde(rename_all = "camelCase")]
    Item {
        #[serde(default = "default_envelope_version")]
        version: u8,
        #[serde(default)]
        recipient_device_ids: Vec<String>,
        record: SyncItemRecord,
    },
    /// Signed device registry introduction (`VaultDeviceIntroV1`).
    #[serde(rename_all = "camelCase")]
    Device {
        #[serde(default = "default_envelope_version")]
        version: u8,
        intro: VaultDeviceIntroV1,
    },
    /// Manifest for an oversized `SyncItemRecord` split across immutable sealed chunks.
    #[serde(rename_all = "camelCase")]
    Manifest {
        #[serde(default = "default_envelope_version")]
        version: u8,
        item_id: String,
        #[serde(default)]
        recipient_device_ids: Vec<String>,
        total_bytes: usize,
        sha256: String,
        chunk_ids: Vec<String>,
        writer_device_id: String,
        item_version: i64,
    },
    /// One content-addressed sealed chunk referenced by a [`Self::Manifest`].
    #[serde(rename_all = "camelCase")]
    Chunk {
        #[serde(default = "default_envelope_version")]
        version: u8,
        item_id: String,
        sha256: String,
        chunk_index: u32,
        total_chunks: u32,
        data_b64: String,
    },
    /// Sealed owner policy slot reserved for Todo 16.
    #[serde(rename_all = "camelCase")]
    Policy {
        #[serde(default = "default_envelope_version")]
        version: u8,
        #[serde(default)]
        recipient_device_ids: Vec<String>,
        signer_device_id: String,
        payload_b64: String,
        signature_b64: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedRecipients {
    version: i64,
    writer_device_id: String,
    recipient_device_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedChunkData {
    item_id: String,
    sha256: String,
    chunk_index: u32,
    total_chunks: u32,
    data_b64: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StagedManifest {
    item_id: String,
    recipient_device_ids: Vec<String>,
    total_bytes: usize,
    sha256: String,
    chunk_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChunkStagingStore {
    chunks: BTreeMap<String, StagedChunkData>,
    pending_manifests: BTreeMap<String, StagedManifest>,
}

/// Atomically writes serialized JSON to `path` with owner-only permissions on Unix.
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), SyncError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(SyncError::local)?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(SyncError::local)?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = path.with_extension(format!("json.tmp-{}-{seq}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&staged).map_err(SyncError::local)?;
    file.write_all(&bytes).map_err(SyncError::local)?;
    file.flush().map_err(SyncError::local)?;
    file.sync_all().map_err(SyncError::local)?;
    drop(file);
    std::fs::rename(&staged, path).map_err(SyncError::local)?;
    Ok(())
}

/// Loads `<vault_home>/account-sync.json`; returns default (`None` -> defaults ON with browser sync)

fn load_chunk_staging(home: &Path) -> ChunkStagingStore {
    let path = home.join(STAGED_CHUNKS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => ChunkStagingStore::default(),
    }
}

fn save_chunk_staging(home: &Path, staging: &ChunkStagingStore) -> Result<(), SyncError> {
    let path = home.join(STAGED_CHUNKS_FILE);
    if staging.chunks.is_empty() && staging.pending_manifests.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SyncError::local(error)),
        }
    }
    write_json_atomic(&path, staging)
}

fn clear_chunk_staging(home: &Path) -> Result<(), SyncError> {
    let path = home.join(STAGED_CHUNKS_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SyncError::local(error)),
    }
}

/// Serializes one `SyncItemRecord` into either a single inline `Item` envelope or content-addressed
/// `Chunk` envelopes followed by a `Manifest` envelope when the inline envelope exceeds
/// [`VAULT_INLINE_ENVELOPE_MAX_BYTES`].
///
/// Returned tuples are `(blind_record_id, envelope_json_bytes)` in upload order (chunks FIRST,
/// manifest LAST).
pub fn encode_item_for_mailbox(
    key: &SyncKey,
    record: &SyncItemRecord,
    recipient_device_ids: &[String],
) -> Result<Vec<(String, Vec<u8>)>, SyncError> {
    let mut recipients = recipient_device_ids.to_vec();
    recipients.sort();
    recipients.dedup();

    let item_record_id = vault_item_record_id(key, &record.id);
    let inline = VaultMailboxEnvelope::Item {
        version: VAULT_MAILBOX_ENVELOPE_VERSION,
        recipient_device_ids: recipients.clone(),
        record: record.clone(),
    };
    let inline_bytes = serde_json::to_vec(&inline).map_err(SyncError::local)?;
    if inline_bytes.len() <= VAULT_INLINE_ENVELOPE_MAX_BYTES {
        return Ok(vec![(item_record_id, inline_bytes)]);
    }

    let payload_bytes = serde_json::to_vec(record).map_err(SyncError::local)?;
    let content_sha256 = sha256_hex(&payload_bytes);
    let total_chunks_usize = payload_bytes
        .len()
        .div_ceil(VAULT_CHUNK_PLAINTEXT_BYTES)
        .max(1);
    if total_chunks_usize > MAX_MANIFEST_CHUNKS {
        return Err(SyncError::Local(format!(
            "vault item requires {total_chunks_usize} chunks (max {MAX_MANIFEST_CHUNKS})"
        )));
    }
    let total_chunks = u32::try_from(total_chunks_usize).map_err(SyncError::local)?;

    let mut out = Vec::with_capacity(total_chunks_usize + 1);
    let mut chunk_ids = Vec::with_capacity(total_chunks_usize);
    for (idx, slice) in payload_bytes
        .chunks(VAULT_CHUNK_PLAINTEXT_BYTES)
        .enumerate()
    {
        let chunk_index = u32::try_from(idx).map_err(SyncError::local)?;
        let chunk_id = vault_chunk_record_id(key, &record.id, &content_sha256, chunk_index);
        let env = VaultMailboxEnvelope::Chunk {
            version: VAULT_MAILBOX_ENVELOPE_VERSION,
            item_id: record.id.clone(),
            sha256: content_sha256.clone(),
            chunk_index,
            total_chunks,
            data_b64: BASE64.encode(slice),
        };
        let bytes = serde_json::to_vec(&env).map_err(SyncError::local)?;
        chunk_ids.push(chunk_id.clone());
        out.push((chunk_id, bytes));
    }

    let manifest = VaultMailboxEnvelope::Manifest {
        version: VAULT_MAILBOX_ENVELOPE_VERSION,
        item_id: record.id.clone(),
        recipient_device_ids: recipients,
        total_bytes: payload_bytes.len(),
        sha256: content_sha256,
        chunk_ids,
        writer_device_id: record.writer_device_id.clone(),
        item_version: record.version,
    };
    let manifest_bytes = serde_json::to_vec(&manifest).map_err(SyncError::local)?;
    if manifest_bytes.len() > VAULT_INLINE_ENVELOPE_MAX_BYTES {
        return Err(SyncError::Local(
            "vault item manifest exceeds 64 KiB record cap".into(),
        ));
    }
    out.push((item_record_id, manifest_bytes));
    Ok(out)
}

/// Verifies that a decoded [`VaultMailboxEnvelope`] belongs to `record_id` under `key`.
fn verify_envelope_record_id(
    key: &SyncKey,
    record_id: &str,
    envelope: &VaultMailboxEnvelope,
) -> Result<(), SyncError> {
    let expected = match envelope {
        VaultMailboxEnvelope::Item { record, .. } => vault_item_record_id(key, &record.id),
        VaultMailboxEnvelope::Device { intro, .. } => {
            vault_device_record_id(key, &intro.sender_device_id)
        }
        VaultMailboxEnvelope::Manifest { item_id, .. } => vault_item_record_id(key, item_id),
        VaultMailboxEnvelope::Chunk {
            item_id,
            sha256,
            chunk_index,
            ..
        } => vault_chunk_record_id(key, item_id, sha256, *chunk_index),
        VaultMailboxEnvelope::Policy { .. } => vault_policy_record_id(key),
    };
    if expected == record_id {
        Ok(())
    } else {
        Err(SyncError::Local(
            "vault mailbox envelope record id does not match blind HMAC tag".into(),
        ))
    }
}

fn legacy_recipients_meta_key(item_id: &str) -> String {
    format!("{MAILBOX_RECIPIENTS_KEY_PREFIX}{item_id}")
}

fn load_legacy_recorded_recipients(store: &Store<'_>, item_id: &str) -> Option<RecordedRecipients> {
    let bytes = store
        .get_meta(&legacy_recipients_meta_key(item_id))
        .ok()??;
    if bytes.is_empty() {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// In-memory view of `MAILBOX_RECIPIENTS_MAP_KEY` for one locked vault operation.
///
/// Batches all reads into a single `get_meta` and all updates into a single `set_meta`, avoiding
/// O(N) per-item SQLite autocommit transactions during pulls, outbound scans, and rekeys.
struct RecordedRecipientsCache {
    entries: BTreeMap<String, RecordedRecipients>,
    /// True once `MAILBOX_RECIPIENTS_MAP_KEY` is authoritative in the store. When false
    /// (pre-upgrade stores), misses fall back to legacy per-item keys until the first flush/clear.
    consolidated: bool,
    dirty: bool,
}

impl RecordedRecipientsCache {
    fn load(store: &Store<'_>) -> Self {
        if let Ok(Some(bytes)) = store.get_meta(MAILBOX_RECIPIENTS_MAP_KEY) {
            if !bytes.is_empty() {
                if let Ok(entries) =
                    serde_json::from_slice::<BTreeMap<String, RecordedRecipients>>(&bytes)
                {
                    return Self {
                        entries,
                        consolidated: true,
                        dirty: false,
                    };
                }
            }
        }
        Self {
            entries: BTreeMap::new(),
            consolidated: false,
            dirty: false,
        }
    }

    fn get(&mut self, store: &Store<'_>, item_id: &str) -> Option<&RecordedRecipients> {
        if !self.consolidated && !self.entries.contains_key(item_id) {
            if let Some(legacy) = load_legacy_recorded_recipients(store, item_id) {
                self.entries.insert(item_id.to_owned(), legacy);
            }
        }
        self.entries.get(item_id)
    }

    fn record(
        &mut self,
        item_id: &str,
        version: i64,
        writer_device_id: &str,
        recipients: &[String],
    ) {
        let mut sorted = recipients.to_vec();
        sorted.sort();
        sorted.dedup();
        let payload = RecordedRecipients {
            version,
            writer_device_id: writer_device_id.to_owned(),
            recipient_device_ids: sorted,
        };
        if self.entries.get(item_id) != Some(&payload) {
            self.entries.insert(item_id.to_owned(), payload);
            self.dirty = true;
        }
    }

    fn flush(&mut self, store: &mut Store<'_>) -> Result<(), DeviceSyncError> {
        if !self.dirty {
            return Ok(());
        }
        if !self.consolidated {
            // One-time upgrade: fold any untouched legacy per-item entries into the consolidated
            // map before marking it authoritative so no pre-upgrade entries are dropped.
            if let Ok(ids) = store.all_item_ids() {
                for id in ids {
                    let id_str = id.to_string();
                    if !self.entries.contains_key(&id_str) {
                        if let Some(legacy) = load_legacy_recorded_recipients(store, &id_str) {
                            self.entries.insert(id_str, legacy);
                        }
                    }
                }
            }
        }
        let bytes = serde_json::to_vec(&self.entries).map_err(|_| DeviceSyncError::Store)?;
        store
            .set_meta(MAILBOX_RECIPIENTS_MAP_KEY, &bytes)
            .map_err(|_| DeviceSyncError::Store)?;
        self.consolidated = true;
        self.dirty = false;
        Ok(())
    }

    fn clear(&mut self, store: &mut Store<'_>) -> Result<(), DeviceSyncError> {
        self.entries.clear();
        self.consolidated = true;
        self.dirty = false;
        clear_all_recorded_recipients(store)
    }
}

fn clear_all_recorded_recipients(store: &mut Store<'_>) -> Result<(), DeviceSyncError> {
    store
        .set_meta(MAILBOX_RECIPIENTS_MAP_KEY, b"{}")
        .map_err(|_| DeviceSyncError::Store)
}

/// Abstraction over local vault store access.
///
/// Production uses [`BrokerVaultStoreAccess`] backed by the daemon's [`VaultBrokerSlot`];
/// cross-platform hermetic tests use [`DirectVaultStoreAccess`] with an in-memory `Identity` and
/// isolated temp-dir `Store` + `Audit` without touching the host's OS keystore.
pub trait VaultStoreAccess: Send + Sync {
    /// Whether the vault store is ready to sync right now.
    fn is_ready(&self) -> bool;

    /// Vault home directory (`vault.db`, `account-sync.json`, `removal-rotation.json`).
    fn home(&self) -> Result<PathBuf, SyncError>;

    /// Executes `op` while holding `<vault_home>/vault-store.lock` with an authorized `Store`,
    /// device `Identity`, and optional signed `AuditSink`.
    fn with_vault_locked(
        &self,
        op: &mut dyn FnMut(
            &Path,
            &mut Store<'_>,
            &Identity,
            Option<&dyn AuditSink>,
            &VaultStoreLockGuard,
        ) -> Result<(), SyncError>,
    ) -> Result<(), SyncError>;

    /// Presence confirmation boundary for interactive machine removal.
    fn presence(&self) -> Arc<dyn Presence>;
}

/// Production [`VaultStoreAccess`] backed by the daemon's [`VaultBrokerSlot`].
pub struct BrokerVaultStoreAccess {
    vault: Arc<VaultBrokerSlot>,
}

impl BrokerVaultStoreAccess {
    #[must_use]
    pub fn new(vault: Arc<VaultBrokerSlot>) -> Self {
        Self { vault }
    }

    fn run_broker_lookup(&self) -> Option<Arc<keyferryx_core::service::Broker>> {
        let vault = Arc::clone(&self.vault);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(vault.broker()),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?
                .block_on(vault.broker()),
        }
    }
}

impl VaultStoreAccess for BrokerVaultStoreAccess {
    fn is_ready(&self) -> bool {
        self.vault.is_ready()
    }

    fn home(&self) -> Result<PathBuf, SyncError> {
        if let Some(home) = self.vault.home() {
            return Ok(home);
        }
        Err(SyncError::Vault("vault broker unavailable".into()))
    }

    fn with_vault_locked(
        &self,
        op: &mut dyn FnMut(
            &Path,
            &mut Store<'_>,
            &Identity,
            Option<&dyn AuditSink>,
            &VaultStoreLockGuard,
        ) -> Result<(), SyncError>,
    ) -> Result<(), SyncError> {
        let broker = self
            .run_broker_lookup()
            .ok_or_else(|| SyncError::Vault("vault broker unavailable".into()))?;
        let home = broker.home();
        let identity = owner_ipc::load_identity(home)
            .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
        let lock =
            store_lock::acquire(home).map_err(|error| SyncError::Vault(error.to_string()))?;
        let mut store = open_authorized_store(home, &identity)
            .map_err(|error| SyncError::Vault(error.to_string()))?;
        let sink = BrokerAuditSink::new(&broker, &identity);
        op(home, &mut store, &identity, Some(&sink), &lock)
    }

    fn presence(&self) -> Arc<dyn Presence> {
        self.vault.presence()
    }
}

struct LocalAuditSink<'a> {
    audit: &'a Audit,
    guard: &'a WriterGuard,
}

impl AuditSink for LocalAuditSink<'_> {
    fn append(&self, record: &Record) -> Result<(), DeviceSyncError> {
        self.audit
            .append(self.guard, record)
            .map_err(|_| DeviceSyncError::Audit)
    }
}

/// Direct [`VaultStoreAccess`] operating on a temp or isolated vault home with an explicit
/// `Identity` and `Presence` (used by hermetic cross-platform tests).
pub struct DirectVaultStoreAccess {
    home: PathBuf,
    identity: Arc<Identity>,
    presence: Arc<dyn Presence>,
    audit_gate: Mutex<()>,
}

impl DirectVaultStoreAccess {
    #[must_use]
    pub fn new(home: PathBuf, identity: Arc<Identity>, presence: Arc<dyn Presence>) -> Self {
        Self {
            home,
            identity,
            presence,
            audit_gate: Mutex::new(()),
        }
    }

    #[must_use]
    pub fn identity(&self) -> &Arc<Identity> {
        &self.identity
    }
}

impl VaultStoreAccess for DirectVaultStoreAccess {
    fn is_ready(&self) -> bool {
        true
    }

    fn home(&self) -> Result<PathBuf, SyncError> {
        Ok(self.home.clone())
    }

    fn with_vault_locked(
        &self,
        op: &mut dyn FnMut(
            &Path,
            &mut Store<'_>,
            &Identity,
            Option<&dyn AuditSink>,
            &VaultStoreLockGuard,
        ) -> Result<(), SyncError>,
    ) -> Result<(), SyncError> {
        std::fs::create_dir_all(&self.home).map_err(SyncError::local)?;
        let _audit_gate = self
            .audit_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let lock =
            store_lock::acquire(&self.home).map_err(|error| SyncError::Vault(error.to_string()))?;
        let mut store = open_authorized_store(&self.home, &self.identity)
            .map_err(|error| SyncError::Vault(error.to_string()))?;
        let writer_guard = WriterLock::acquire(&self.home).ok();
        let audit = writer_guard.as_ref().and_then(|_| {
            Audit::open(
                &self.home,
                &self.identity,
                NonZeroU64::new(AUDIT_ROTATION_BYTES).expect("non-zero rotation"),
            )
            .ok()
        });
        match (&audit, &writer_guard) {
            (Some(audit), Some(guard)) => {
                let sink = LocalAuditSink { audit, guard };
                op(&self.home, &mut store, &self.identity, Some(&sink), &lock)
            }
            _ => op(&self.home, &mut store, &self.identity, None, &lock),
        }
    }

    fn presence(&self) -> Arc<dyn Presence> {
        Arc::clone(&self.presence)
    }
}

/// Encrypted account mailbox coordinator for one daemon's vault.
pub struct VaultAccountMailbox {
    store_access: Arc<dyn VaultStoreAccess>,
    policy_hook: Mutex<Option<Arc<dyn VaultPolicyHook>>>,
    /// Set of peer device IDs seen during the latest pull pass, flushed to telemetry on commit.
    recent_peer_activity: Mutex<BTreeSet<String>>,
}

impl VaultAccountMailbox {
    /// Creates a production mailbox backed by the daemon's [`VaultBrokerSlot`].
    #[must_use]
    pub fn for_broker_slot(vault: Arc<VaultBrokerSlot>) -> Self {
        Self::new(Arc::new(BrokerVaultStoreAccess::new(vault)))
    }

    /// Creates a mailbox backed by any [`VaultStoreAccess`] implementation.
    #[must_use]
    pub fn new(store_access: Arc<dyn VaultStoreAccess>) -> Self {
        Self {
            store_access,
            policy_hook: Mutex::new(None),
            recent_peer_activity: Mutex::new(BTreeSet::new()),
        }
    }

    /// Installs or clears the Todo 16 sealed owner policy hook.
    pub fn set_policy_hook(&self, hook: Option<Arc<dyn VaultPolicyHook>>) {
        *self
            .policy_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    /// Whether the underlying vault broker/store is currently ready.
    #[must_use]
    pub fn is_vault_ready(&self) -> bool {
        self.store_access.is_ready()
    }

    /// Vault home path if the vault is ready.
    pub fn home(&self) -> Result<PathBuf, SyncError> {
        self.store_access.home()
    }

    /// Reads the persisted `vault.accountSync` config (`None` defaults ON when browser sync is on).
    #[must_use]
    pub fn account_sync_config(&self) -> VaultAccountSyncConfig {
        self.store_access
            .home()
            .map(|home| load_account_sync_config(&home))
            .unwrap_or_default()
    }

    /// Effective `vault.accountSync` state given whether browser sync is currently enabled.
    #[must_use]
    pub fn is_enabled_for_browser_sync(&self, browser_sync_enabled: bool) -> bool {
        self.account_sync_config().is_enabled(browser_sync_enabled)
    }

    /// Whether a resumable machine removal & sync-key rotation is pending completion.
    #[must_use]
    pub fn has_pending_removal(&self) -> bool {
        self.pending_removal_state()
            .is_some_and(|state| state.step != RemovalRotationStep::Done)
    }

    /// Returns the persisted resumable removal state, if any.
    #[must_use]
    pub fn pending_removal_state(&self) -> Option<RemovalRotationState> {
        let home = self.store_access.home().ok()?;
        load_removal_state(&home).filter(|state| state.step != RemovalRotationStep::Done)
    }

    /// Turns `vault.accountSync` on or off.
    ///
    /// Turning it OFF persists `accountSync = false`, calls `DELETE /api/account/v1/sync/collections/vault`
    /// on the account server when browser sync has an active key, clears local `vault` mirror rows,
    /// and clears local chunk staging. Turning it ON persists `accountSync = true` and marks
    /// `"vault"` for replay so existing server vault records are pulled on the next cycle.
    ///
    /// Returns the number of server records deleted (when disabling).
    pub fn set_account_sync_enabled(
        &self,
        ctx: Option<&SyncContext>,
        shared: Option<&dyn SharedSyncBackend>,
        enabled: bool,
    ) -> Result<u64, SyncError> {
        let home = self.store_access.home()?;
        let mut deleted = 0u64;
        if !enabled {
            if let Some(ctx) = ctx {
                let state = ctx.state()?;
                let config = state.config()?;
                if config.enabled && !config.key_id.is_empty() {
                    let result = ctx
                        .server
                        .delete_collection(&config.key_id, VAULT_COLLECTION)?;
                    deleted = result.deleted;
                }
            }
            save_account_sync_config(
                &home,
                &VaultAccountSyncConfig {
                    account_sync: Some(false),
                },
            )
            .map_err(SyncError::local)?;
            if let Some(shared) = shared {
                let _ = shared.clear_collection_mirror(VAULT_COLLECTION)?;
            }
            clear_chunk_staging(&home)?;
            let mut telemetry = load_account_sync_telemetry(&home);
            telemetry.pending_count = 0;
            telemetry.last_sync_at_ms = None;
            telemetry.device_last_sync_ms.clear();
            let _ = save_account_sync_telemetry(&home, &telemetry);
            return Ok(deleted);
        }

        save_account_sync_config(
            &home,
            &VaultAccountSyncConfig {
                account_sync: Some(true),
            },
        )
        .map_err(SyncError::local)?;
        if let Some(shared) = shared {
            shared.record_unseen_collection_for_replay(VAULT_COLLECTION, 1)?;
        }
        Ok(0)
    }

    /// Applies one batch of decrypted `"vault"` records pulled from the account server.
    ///
    /// Ordering inside a batch:
    /// 1. Verify every envelope's blind HMAC record id.
    /// 2. Apply all `Device` introductions first (fixed-point loop so transitive intros settle in
    ///    one pull, and any revocations apply before items are checked!).
    /// 3. Stage `Chunk` envelopes and reassemble `Manifest` envelopes (fetching missing chunks on
    ///    demand via `server.record` if needed, verifying SHA-256 and `item_id`).
    /// 4. Feed all `Item` and reassembled `Manifest` `SyncItemRecord`s into Todo 7's
    ///    `apply_sync_item_records_with_lock_and_sink` (NO version filter — Todo 1's causal
    ///    ancestors guarantee old/replayed records are no-ops, and undecryptable authenticated
    ///    records are parked without overwriting!).
    /// 5. Check `recipient_device_ids`: if any active local device is missing (or any revoked
    ///    device is still listed) and this device can decrypt the item, re-seal via
    ///    `rekey_store_to_active_devices_with_lock` so the subsequent push heals recipients.
    /// 6. Dispatch any `Policy` envelope to the Todo 16 [`VaultPolicyHook`].
    pub fn apply_pulled_records(
        &self,
        records: &[(String, String, i64, Vec<u8>)],
        key: &SyncKey,
        server: &dyn SyncServer,
    ) -> Result<bool, SyncError> {
        let mut device_intros: Vec<VaultDeviceIntroV1> = Vec::new();
        let mut inline_items: Vec<(SyncItemRecord, Vec<String>)> = Vec::new();
        let mut manifests: Vec<StagedManifest> = Vec::new();
        let mut pulled_chunks: BTreeMap<String, StagedChunkData> = BTreeMap::new();
        let mut policies: Vec<SealedVaultPolicyRecord> = Vec::new();

        for (collection, record_id, _version, plaintext) in records {
            if collection != VAULT_COLLECTION {
                continue;
            }
            let envelope: VaultMailboxEnvelope = match serde_json::from_slice(plaintext) {
                Ok(env) => env,
                Err(error) => {
                    tracing::warn!(%error, "ignoring malformed vault mailbox envelope");
                    continue;
                }
            };
            if let Err(error) = verify_envelope_record_id(key, record_id, &envelope) {
                tracing::warn!(%error, "ignoring vault mailbox envelope with mismatched record id");
                continue;
            }
            match envelope {
                VaultMailboxEnvelope::Device { intro, .. } => {
                    device_intros.push(intro);
                }
                VaultMailboxEnvelope::Item {
                    recipient_device_ids,
                    record,
                    ..
                } => {
                    inline_items.push((record, recipient_device_ids));
                }
                VaultMailboxEnvelope::Manifest {
                    item_id,
                    recipient_device_ids,
                    total_bytes,
                    sha256,
                    chunk_ids,
                    ..
                } => {
                    manifests.push(StagedManifest {
                        item_id,
                        recipient_device_ids,
                        total_bytes,
                        sha256,
                        chunk_ids,
                    });
                }
                VaultMailboxEnvelope::Chunk {
                    item_id,
                    sha256,
                    chunk_index,
                    total_chunks,
                    data_b64,
                    ..
                } => {
                    pulled_chunks.insert(
                        record_id.clone(),
                        StagedChunkData {
                            item_id,
                            sha256,
                            chunk_index,
                            total_chunks,
                            data_b64,
                        },
                    );
                }
                VaultMailboxEnvelope::Policy {
                    recipient_device_ids,
                    signer_device_id,
                    payload_b64,
                    signature_b64,
                    ..
                } => {
                    policies.push(SealedVaultPolicyRecord {
                        recipient_device_ids,
                        signer_device_id,
                        payload_b64,
                        signature_b64,
                    });
                }
            }
        }

        let policy_hook = self
            .policy_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        let mut changed = false;
        let mut peers_seen: BTreeSet<String> = BTreeSet::new();

        self.store_access
            .with_vault_locked(&mut |home, store, identity, sink, lock| {
                let own_id = identity.device_id().to_string();

                // 1. Reassemble chunked items (merging newly pulled chunks with persisted staging +
                //    on-demand server fetch for any chunk written in an earlier batch).
                let mut staging = load_chunk_staging(home);
                let mut staging_dirty = !pulled_chunks.is_empty() || !manifests.is_empty();
                for (chunk_id, data) in &pulled_chunks {
                    staging.chunks.insert(chunk_id.clone(), data.clone());
                }
                for manifest in &manifests {
                    staging
                        .pending_manifests
                        .insert(manifest.item_id.clone(), manifest.clone());
                }

                let mut all_items = inline_items.clone();
                if !staging.pending_manifests.is_empty() {
                    let manifest_keys: Vec<String> =
                        staging.pending_manifests.keys().cloned().collect();
                    for item_id in manifest_keys {
                        let Some(manifest) = staging.pending_manifests.get(&item_id).cloned()
                        else {
                            continue;
                        };
                        if let Some(reassembled) =
                            try_reassemble_manifest(&manifest, &mut staging.chunks, key, server)?
                        {
                            all_items.push((reassembled, manifest.recipient_device_ids.clone()));
                            staging.pending_manifests.remove(&item_id);
                            for chunk_id in &manifest.chunk_ids {
                                staging.chunks.remove(chunk_id);
                            }
                            staging_dirty = true;
                        }
                    }
                }
                if staging_dirty {
                    save_chunk_staging(home, &staging)?;
                }

                // 2. Apply device introductions first in a fixed-point loop so transitive
                //    introductions and revocations take effect before evaluating items.
                let intro_changed = apply_device_intros_fixed_point(
                    store,
                    sink,
                    home,
                    identity,
                    &device_intros,
                    &mut peers_seen,
                    lock,
                )?;
                changed |= intro_changed;

                // 3. Apply all item records through Todo 7's causal merge + parking engine (no
                //    version filter: old records are no-ops via Todo 1's causal ancestors).
                if !all_items.is_empty() {
                    let mut to_apply: Vec<SyncItemRecord> = Vec::with_capacity(all_items.len());
                    for (record, _) in &all_items {
                        if record.writer_device_id != own_id && !record.writer_device_id.is_empty()
                        {
                            peers_seen.insert(record.writer_device_id.clone());
                        }
                        to_apply.push(record.clone());
                    }
                    let merged = apply_sync_item_records_with_lock_and_sink(
                        store, sink, &own_id, &to_apply, lock,
                    )
                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                    if merged.written > 0 {
                        changed = true;
                    }

                    // 4. Inspect recipient lists on readable items and trigger self-healing re-seal if
                    //    any currently active device is missing or any revoked device is still listed.
                    let active_ids: BTreeSet<String> = active_device_ids(store, identity)
                        .map_err(|error| SyncError::Vault(error.code().to_owned()))?
                        .into_iter()
                        .collect();
                    let revoked_ids: BTreeSet<String> = store
                        .list_devices()
                        .map_err(|error| SyncError::Vault(error.to_string()))?
                        .into_iter()
                        .filter(|d| d.revoked_at.is_some())
                        .map(|d| d.device_id.to_string())
                        .collect();
                    let parked = parked_item_ids(store)
                        .map_err(|error| SyncError::Vault(error.code().to_owned()))?;

                    let mut recorded_recipients = RecordedRecipientsCache::load(store);
                    let mut needs_reseal = false;
                    for (record, envelope_recipients) in &all_items {
                        if parked.contains(&record.id) {
                            // Cannot read this item: keep it parked and NEVER re-seal or overwrite it.
                            continue;
                        }
                        let Ok(parsed_id) = ItemId::try_from(record.id.clone()) else {
                            continue;
                        };
                        let Some(row) = store
                            .sync_row(&parsed_id)
                            .map_err(|error| SyncError::Vault(error.to_string()))?
                        else {
                            continue;
                        };

                        let row_matches_pulled = row.version == record.version
                            && (row.writer_device_id == record.writer_device_id
                                || (row.writer_device_id.is_empty()
                                    && record.writer_device_id == own_id));

                        // Record the envelope's recipient list when the stored row still reflects
                        // this pulled record verbatim (flushed once after the loop).
                        if row_matches_pulled && !envelope_recipients.is_empty() {
                            recorded_recipients.record(
                                &record.id,
                                record.version,
                                &record.writer_device_id,
                                envelope_recipients,
                            );
                        }

                        // Only trigger recipient self-healing when this pulled record is current (or
                        // just merged), never when an older replayed record was ignored by causal
                        // ancestors.
                        if merged.written > 0 || row_matches_pulled {
                            let env_set: BTreeSet<&str> =
                                envelope_recipients.iter().map(String::as_str).collect();
                            let missing_active = active_ids
                                .iter()
                                .any(|active_id| !env_set.contains(active_id.as_str()));
                            let includes_revoked = revoked_ids
                                .iter()
                                .any(|revoked_id| env_set.contains(revoked_id.as_str()));
                            if missing_active || includes_revoked {
                                needs_reseal = true;
                            }
                        }
                    }

                    if needs_reseal {
                        let _ = rekey_store_to_active_devices_with_lock(store, identity, lock)
                            .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                        let _ = recorded_recipients.clear(store);
                        changed = true;
                    } else {
                        let _ = recorded_recipients.flush(store);
                    }
                }

                // 5. Extensible sealed owner policy hook (Todo 16).
                if let Some(hook) = &policy_hook {
                    for policy in &policies {
                        if policy.signer_device_id != own_id && !policy.signer_device_id.is_empty()
                        {
                            peers_seen.insert(policy.signer_device_id.clone());
                        }
                        if hook
                            .apply_sealed_policy(home, store, identity, policy)
                            .map_err(SyncError::Vault)?
                        {
                            changed = true;
                        }
                    }
                }

                Ok(())
            })?;

        if !peers_seen.is_empty() {
            let mut guard = self
                .recent_peer_activity
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.extend(peers_seen);
        }

        Ok(changed)
    }

    /// Collects all local outbound `(collection = "vault", blind_record_id, envelope_bytes)`
    /// records ready for the account mailbox.
    ///
    /// * Never exports parked undecryptable items (so they are never overwritten on the server).
    /// * Splits any item whose envelope exceeds [`VAULT_INLINE_ENVELOPE_MAX_BYTES`] into chunks
    ///   (emitted first) + one manifest (emitted last).
    /// * Includes this device's signed `VaultDeviceIntroV1` at `HMAC(key, "device" || ownId)`.
    /// * Includes sealed owner policy ONLY when a Todo 16 [`VaultPolicyHook`] is installed.
    pub fn collect_outbound_records(
        &self,
        key: &SyncKey,
    ) -> Result<Vec<(String, String, Vec<u8>)>, SyncError> {
        let policy_hook = self
            .policy_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut out: Vec<(String, String, Vec<u8>)> = Vec::new();

        self.store_access
            .with_vault_locked(&mut |home, store, identity, _sink, lock| {
                let own_id = identity.device_id().to_string();
                let active_ids = active_device_ids(store, identity)
                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                let active_set: BTreeSet<&str> = active_ids.iter().map(String::as_str).collect();
                let revoked_set: BTreeSet<String> = store
                    .list_devices()
                    .map_err(|error| SyncError::Vault(error.to_string()))?
                    .into_iter()
                    .filter(|d| d.revoked_at.is_some())
                    .map(|d| d.device_id.to_string())
                    .collect();

                // Self-heal any locally stored item whose remembered recipient list is missing an
                // active device or still lists a revoked device (e.g. after a device enrollment or
                // revocation that didn't trigger an immediate push).
                let parked = parked_item_ids(store)
                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                let mut recorded_recipients = RecordedRecipientsCache::load(store);
                let mut needs_reseal = false;
                for id in store
                    .all_item_ids()
                    .map_err(|error| SyncError::Vault(error.to_string()))?
                {
                    let id_str = id.to_string();
                    if parked.contains(&id_str) {
                        continue;
                    }
                    if let Some(recorded) = recorded_recipients.get(store, &id_str) {
                        if let Ok(Some(row)) = store.sync_row(&id) {
                            if row.version == recorded.version
                                && row.writer_device_id == recorded.writer_device_id
                            {
                                let rec_set: BTreeSet<&str> = recorded
                                    .recipient_device_ids
                                    .iter()
                                    .map(String::as_str)
                                    .collect();
                                let missing_active =
                                    active_set.iter().any(|id| !rec_set.contains(*id));
                                let includes_revoked =
                                    revoked_set.iter().any(|id| rec_set.contains(id.as_str()));
                                if missing_active || includes_revoked {
                                    needs_reseal = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                if needs_reseal {
                    let _ = rekey_store_to_active_devices_with_lock(store, identity, lock)
                        .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                    let _ = recorded_recipients.clear(store);
                }

                // 1. Device introduction record at HMAC(sync_key, "device" || own_device_id).
                let intro = build_device_introduction_for_peer(store, identity, true)
                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                let device_record_id = vault_device_record_id(key, &own_id);
                let device_env = VaultMailboxEnvelope::Device {
                    version: VAULT_MAILBOX_ENVELOPE_VERSION,
                    intro,
                };
                let device_bytes = serde_json::to_vec(&device_env).map_err(SyncError::local)?;
                out.push((VAULT_COLLECTION.to_string(), device_record_id, device_bytes));

                // 2. Decryptable, non-parked item records (inline or chunks + manifest).
                let records =
                    collect_sync_item_records_with_lock(store, identity, true, false, lock)
                        .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                for record in records {
                    let recipients = match recorded_recipients.get(store, &record.id) {
                        Some(recorded)
                            if record.writer_device_id != own_id
                                && recorded.version == record.version
                                && recorded.writer_device_id == record.writer_device_id =>
                        {
                            recorded.recipient_device_ids.clone()
                        }
                        _ => active_ids.clone(),
                    };
                    for (record_id, bytes) in encode_item_for_mailbox(key, &record, &recipients)? {
                        out.push((VAULT_COLLECTION.to_string(), record_id, bytes));
                    }
                }

                // 3. Extensible sealed owner policy record (Todo 16 hook; skipped when None).
                if let Some(hook) = &policy_hook {
                    if let Some(policy) = hook
                        .export_sealed_policy(home, store, identity)
                        .map_err(SyncError::Vault)?
                    {
                        let mut recipients = policy.recipient_device_ids;
                        recipients.sort();
                        recipients.dedup();
                        let policy_env = VaultMailboxEnvelope::Policy {
                            version: VAULT_MAILBOX_ENVELOPE_VERSION,
                            recipient_device_ids: recipients,
                            signer_device_id: policy.signer_device_id,
                            payload_b64: policy.payload_b64,
                            signature_b64: policy.signature_b64,
                        };
                        let bytes = serde_json::to_vec(&policy_env).map_err(SyncError::local)?;
                        out.push((
                            VAULT_COLLECTION.to_string(),
                            vault_policy_record_id(key),
                            bytes,
                        ));
                    }
                }

                Ok(())
            })?;

        Ok(out)
    }

    /// Counts how many local decryptable vault items have NOT yet been uploaded to `sync_mirror`
    /// under `key`. Used by `vault status` (`pendingCount`).
    pub fn pending_item_count(
        &self,
        key: &SyncKey,
        shared: &dyn SharedSyncBackend,
    ) -> Result<usize, SyncError> {
        let mut pending = 0usize;
        self.store_access
            .with_vault_locked(&mut |_home, store, identity, _sink, lock| {
                let own_id = identity.device_id().to_string();
                let active_ids = active_device_ids(store, identity)
                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                let mut recorded_recipients = RecordedRecipientsCache::load(store);
                let records =
                    collect_sync_item_records_with_lock(store, identity, true, false, lock)
                        .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                for record in records {
                    let recipients = match recorded_recipients.get(store, &record.id) {
                        Some(recorded)
                            if record.writer_device_id != own_id
                                && recorded.version == record.version
                                && recorded.writer_device_id == record.writer_device_id =>
                        {
                            recorded.recipient_device_ids.clone()
                        }
                        _ => active_ids.clone(),
                    };
                    let encoded = encode_item_for_mailbox(key, &record, &recipients)?;
                    // Check the item/manifest record (always last in `encoded`).
                    if let Some((record_id, bytes)) = encoded.last() {
                        let digest = sha256_hex(bytes);
                        let mirrored = shared.get_mirror(VAULT_COLLECTION, record_id)?;
                        if mirrored.as_ref().map(|(_, hash)| hash.as_str()) != Some(digest.as_str())
                        {
                            pending += 1;
                        }
                    }
                }
                Ok(())
            })?;
        Ok(pending)
    }

    /// Updates persisted account-mailbox sync telemetry after a sync cycle commits.
    pub fn record_sync_committed(&self, synced_at_ms: i64) -> Result<(), SyncError> {
        let home = self.store_access.home()?;
        let ts = u64::try_from(synced_at_ms.max(0)).unwrap_or(0);
        let mut telemetry = load_account_sync_telemetry(&home);
        telemetry.last_sync_at_ms = Some(ts);
        telemetry.pending_count = 0;

        let peers: Vec<String> = {
            let mut guard = self
                .recent_peer_activity
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let drained: Vec<String> = guard.iter().cloned().collect();
            guard.clear();
            drained
        };
        for peer_id in peers {
            telemetry.device_last_sync_ms.insert(peer_id, ts);
        }
        // Any currently active enrolled peer device also gets the mailbox sync timestamp when
        // it has no more-specific timestamp yet (outbound upload is now waiting in the mailbox).
        let _ = self
            .store_access
            .with_vault_locked(&mut |_home, store, identity, _sink, _lock| {
                let own_id = identity.device_id().to_string();
                if let Ok(devices) = store.list_devices() {
                    for device in devices {
                        if device.revoked_at.is_none() {
                            let id = device.device_id.to_string();
                            if id != own_id {
                                telemetry.device_last_sync_ms.insert(id, ts);
                            }
                        }
                    }
                }
                Ok(())
            });

        save_account_sync_telemetry(&home, &telemetry).map_err(SyncError::local)
    }

    /// Computes live per-device `vault status` combining direct paired-host state and account
    /// mailbox state (including live `pendingCount` against `sync_mirror` when `key` & `shared`
    /// are available).
    pub fn status_report(
        &self,
        browser_sync_enabled: bool,
        key: Option<&SyncKey>,
        shared: Option<&dyn SharedSyncBackend>,
        direct_hosts: &[DirectDeviceStatus],
    ) -> Result<VaultSyncStatusReport, SyncError> {
        let home = self.store_access.home().map_err(SyncError::local)?;
        let account_sync_enabled = self.is_enabled_for_browser_sync(browser_sync_enabled);
        let removal = load_removal_state(&home).filter(|s| s.step != RemovalRotationStep::Done);
        let rotation_pending = removal.is_some();
        let pending_rotation_device_id = removal.map(|s| s.target_device_id);
        let telemetry = load_account_sync_telemetry(&home);

        let account_pending_count = if account_sync_enabled {
            match (key, shared) {
                (Some(key), Some(shared)) => self.pending_item_count(key, shared)?,
                _ => telemetry.pending_count,
            }
        } else {
            0
        };

        let mut enrolled_devices: Vec<(String, String)> = Vec::new();
        let mut local_item_count: usize = 0;
        self.store_access
            .with_vault_locked(&mut |_home, store, identity, _sink, _lock| {
                let own_id = identity.device_id().to_string();
                local_item_count = store
                    .all_item_ids()
                    .map_err(|error| SyncError::Vault(error.to_string()))?
                    .len();
                for device in store
                    .list_devices()
                    .map_err(|error| SyncError::Vault(error.to_string()))?
                {
                    if device.revoked_at.is_none() {
                        let id = device.device_id.to_string();
                        if id != own_id {
                            enrolled_devices.push((id, device.name));
                        }
                    }
                }
                Ok(())
            })?;

        let direct_by_device: BTreeMap<&str, &DirectDeviceStatus> = direct_hosts
            .iter()
            .filter_map(|row| row.device_id.as_deref().map(|id| (id, row)))
            .collect();

        let mut devices = Vec::with_capacity(enrolled_devices.len());
        let mut seen_ids = BTreeSet::new();
        for (device_id, name) in enrolled_devices {
            seen_ids.insert(device_id.clone());
            let direct = direct_by_device.get(device_id.as_str()).copied();
            let direct_last = direct.and_then(|d| d.last_sync_at_ms);
            let direct_pending = direct.map_or(local_item_count, |d| d.pending_count);
            let account_last = if account_sync_enabled {
                telemetry
                    .device_last_sync_ms
                    .get(&device_id)
                    .copied()
                    .or(telemetry.last_sync_at_ms)
            } else {
                None
            };
            let has_direct = direct.is_some_and(|d| d.last_sync_at_ms.is_some() || d.online);
            let has_account = account_sync_enabled && account_last.is_some();
            let (route, last_sync, pending_count) = match (has_direct, has_account) {
                (true, true) => (
                    VaultSyncRoute::Both,
                    direct_last.max(account_last),
                    direct_pending.min(account_pending_count),
                ),
                (true, false) => (VaultSyncRoute::Direct, direct_last, direct_pending),
                (false, true) => (VaultSyncRoute::Account, account_last, account_pending_count),
                (false, false) => (
                    VaultSyncRoute::None,
                    None,
                    if account_sync_enabled {
                        account_pending_count
                    } else {
                        direct_pending
                    },
                ),
            };
            let last_error = direct.and_then(|d| d.last_error.clone());
            let plain_error = last_error.as_deref().map(plain_sync_error);
            devices.push(VaultDeviceSyncStatus {
                device_id,
                name: direct
                    .map(|d| d.display_label.clone())
                    .filter(|label| !label.is_empty())
                    .unwrap_or(name),
                host_id: direct.map(|d| d.host_id.clone()),
                last_sync,
                route,
                pending_count,
                last_error,
                plain_error,
            });
        }

        // Also include any paired host not yet in `devices` (e.g. pending enrollment).
        for direct in direct_hosts {
            let key_id = direct
                .device_id
                .clone()
                .unwrap_or_else(|| direct.host_id.clone());
            if seen_ids.contains(&key_id) {
                continue;
            }
            let last_error = direct.last_error.clone();
            let plain_error = last_error.as_deref().map(plain_sync_error);
            devices.push(VaultDeviceSyncStatus {
                device_id: key_id,
                name: direct.display_label.clone(),
                host_id: Some(direct.host_id.clone()),
                last_sync: direct.last_sync_at_ms,
                route: if direct.last_sync_at_ms.is_some() || direct.online {
                    VaultSyncRoute::Direct
                } else {
                    VaultSyncRoute::None
                },
                pending_count: direct.pending_count,
                last_error,
                plain_error,
            });
        }

        let policy_sync = Some(policy_sync::load_policy_sync_status(&home));

        Ok(VaultSyncStatusReport {
            account_sync_enabled,
            rotation_pending,
            pending_rotation_device_id,
            account_last_sync: if account_sync_enabled {
                telemetry.last_sync_at_ms
            } else {
                None
            },
            account_pending_count,
            policy_sync,
            devices,
        })
    }

    /// Pulls and applies all peer vault device introductions (including revocations) from `server`
    /// under `key`, failing closed on server or vault errors. Also honors locally recorded pending
    /// removals and rekeys the local vault store if any new revocations took effect.
    pub fn pull_and_apply_revocations(
        &self,
        server: &dyn SyncServer,
        key: &SyncKey,
    ) -> Result<(), SyncError> {
        let intros = pull_device_intros_from_server(server, key)?;
        let mut peers_seen = BTreeSet::new();
        let mut any_revoked = false;
        self.store_access
            .with_vault_locked(&mut |home, store, identity, sink, lock| {
                let before_revoked: BTreeSet<String> = store
                    .list_devices()
                    .map_err(|error| SyncError::Vault(error.to_string()))?
                    .into_iter()
                    .filter(|d| d.revoked_at.is_some())
                    .map(|d| d.device_id.to_string())
                    .collect();

                let _ = apply_device_intros_fixed_point(
                    store,
                    sink,
                    home,
                    identity,
                    &intros,
                    &mut peers_seen,
                    lock,
                )?;

                let mut locally_removed_ids: BTreeSet<String> = BTreeSet::new();
                if let Some(pending) = load_removal_state(home) {
                    if pending.step != RemovalRotationStep::Done {
                        locally_removed_ids.insert(pending.target_device_id);
                    }
                }
                for removed_id in ferryx_vault::auto_sync::removed_device_ids_in_links(home) {
                    locally_removed_ids.insert(removed_id);
                }
                let own_id = identity.device_id().to_string();
                for target_id in &locally_removed_ids {
                    if target_id == &own_id {
                        continue;
                    }
                    match revoke_device_only_with_lock(
                        store,
                        sink,
                        home,
                        identity,
                        target_id,
                        "pre_seal_revocation_fence",
                        lock,
                    ) {
                        Ok(_) | Err(DeviceSyncError::DeviceNotApproved) => {}
                        Err(error) => return Err(SyncError::Vault(error.code().to_owned())),
                    }
                }

                let after_revoked: BTreeSet<String> = store
                    .list_devices()
                    .map_err(|error| SyncError::Vault(error.to_string()))?
                    .into_iter()
                    .filter(|d| d.revoked_at.is_some())
                    .map(|d| d.device_id.to_string())
                    .collect();
                if after_revoked != before_revoked {
                    any_revoked = true;
                }
                Ok(())
            })?;

        if any_revoked {
            self.store_access
                .with_vault_locked(&mut |_home, store, identity, _sink, lock| {
                    let _ = rekey_store_to_active_devices_with_lock(store, identity, lock)
                        .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                    let _ = clear_all_recorded_recipients(store);
                    Ok(())
                })?;
        }
        Ok(())
    }

    /// Uploads this device's signed `VaultMailboxEnvelope::Device` introduction (including all
    /// known revocations) under `key` so any peer adopting `key` immediately observes revocations
    /// even before a full `ReuploadAll` cycle completes.
    pub fn upload_own_device_intro(
        &self,
        server: &dyn SyncServer,
        key: &SyncKey,
    ) -> Result<(), SyncError> {
        let mut record_id = String::new();
        let mut device_bytes = Vec::new();
        self.store_access
            .with_vault_locked(&mut |_home, store, identity, _sink, _lock| {
                let own_id = identity.device_id().to_string();
                let intro = build_device_introduction_for_peer(store, identity, true)
                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                record_id = vault_device_record_id(key, &own_id);
                let device_env = VaultMailboxEnvelope::Device {
                    version: VAULT_MAILBOX_ENVELOPE_VERSION,
                    intro,
                };
                device_bytes = serde_json::to_vec(&device_env).map_err(SyncError::local)?;
                Ok(())
            })?;

        let mut expected_version = match server.record(VAULT_COLLECTION, &record_id)? {
            Some(existing) => existing.version,
            None => 0,
        };
        for attempt in 0..3 {
            let next_version = expected_version + 1;
            let ciphertext = seal_record(
                key,
                VAULT_COLLECTION,
                &record_id,
                next_version,
                &device_bytes,
            );
            let batch = SyncWriteBatch {
                records: vec![SyncWrite {
                    collection: VAULT_COLLECTION.to_string(),
                    id: record_id.clone(),
                    expected_version,
                    ciphertext: BASE64.encode(ciphertext),
                }],
            };
            match server.write(&key.key_id(), &batch) {
                Ok(_) => return Ok(()),
                Err(WriteFailure::Conflict(conflicts)) if attempt < 2 => {
                    if let Some((_, _, ver)) = conflicts
                        .into_iter()
                        .find(|(c, id, _)| c == VAULT_COLLECTION && id == &record_id)
                    {
                        expected_version = ver;
                    } else {
                        return Err(SyncError::Conflict);
                    }
                }
                Err(WriteFailure::Conflict(_)) => return Err(SyncError::Conflict),
                Err(WriteFailure::Other(err)) => return Err(err),
            }
        }
        Err(SyncError::Conflict)
    }

    /// Pre-seal revocation fence: pulls and applies all known revocations (from the account
    /// mailbox under `pull_key` when reachable, from `known_intros`, and from any locally recorded
    /// removal/link state) BEFORE sealing `key_to_seal` strictly to active, unrevoked vault
    /// devices.
    ///
    /// Guarantees that a revoked device NEVER appears as a recipient of a new sync key.
    pub fn seal_sync_key_with_revocation_fence(
        &self,
        account_id: &str,
        key_to_seal: &SyncKey,
        server: Option<&dyn SyncServer>,
        pull_key: Option<&SyncKey>,
        known_intros: &[VaultDeviceIntroV1],
    ) -> Result<Vec<SealedSyncKey>, SyncError> {
        let mut all_intros = known_intros.to_vec();
        if let (Some(server), Some(pull_key)) = (server, pull_key) {
            // Fail-closed scan of vault device introductions under the current key before
            // sealing so any revocation written by another peer is always applied first.
            let pulled_intros = pull_device_intros_from_server(server, pull_key)?;
            all_intros.extend(pulled_intros);
        }

        let mut sealed_copies: Vec<SealedSyncKey> = Vec::new();
        self.store_access
            .with_vault_locked(&mut |home, store, identity, sink, lock| {
                let mut peers_seen = BTreeSet::new();
                let _ = apply_device_intros_fixed_point(
                    store,
                    sink,
                    home,
                    identity,
                    &all_intros,
                    &mut peers_seen,
                    lock,
                )?;

                // Also honor any locally persisted removal target or removed paired-host link.
                let mut locally_removed_ids: BTreeSet<String> = BTreeSet::new();
                if let Some(pending) = load_removal_state(home) {
                    if pending.step != RemovalRotationStep::Done {
                        locally_removed_ids.insert(pending.target_device_id);
                    }
                }
                for removed_id in ferryx_vault::auto_sync::removed_device_ids_in_links(home) {
                    locally_removed_ids.insert(removed_id);
                }
                let own_id = identity.device_id().to_string();
                for target_id in &locally_removed_ids {
                    if target_id == &own_id {
                        continue;
                    }
                    match revoke_device_only_with_lock(
                        store,
                        sink,
                        home,
                        identity,
                        target_id,
                        "pre_seal_revocation_fence",
                        lock,
                    ) {
                        Ok(_) | Err(DeviceSyncError::DeviceNotApproved) => {}
                        Err(error) => return Err(SyncError::Vault(error.code().to_owned())),
                    }
                }

                let devices = store
                    .list_devices()
                    .map_err(|error| SyncError::Vault(error.to_string()))?;
                let revoked_ids: BTreeSet<String> = devices
                    .iter()
                    .filter(|d| d.revoked_at.is_some())
                    .map(|d| d.device_id.to_string())
                    .collect();
                let active_devices: Vec<_> = devices
                    .into_iter()
                    .filter(|d| {
                        d.revoked_at.is_none()
                            && !locally_removed_ids.contains(&d.device_id.to_string())
                    })
                    .collect();

                let copies = seal_for_devices(
                    identity,
                    &active_devices,
                    account_id,
                    &key_to_seal.key_id(),
                    key_to_seal.bytes(),
                )
                .map_err(|error| SyncError::Vault(error.to_string()))?;

                // Defense in depth: verify ZERO revoked devices appear in the sealed output.
                for copy in &copies {
                    if revoked_ids.contains(&copy.recipient_device_id)
                        || locally_removed_ids.contains(&copy.recipient_device_id)
                    {
                        return Err(SyncError::Vault(
                            "refusing to seal sync key to a revoked device".into(),
                        ));
                    }
                }
                sealed_copies = copies;
                Ok(())
            })?;

        Ok(sealed_copies)
    }

    /// Initiates the unified 5-step machine removal across vault and browser sync with presence
    /// confirmation. Persists resumable state in `<vault_home>/removal-rotation.json`.
    pub fn remove_machine(
        self: &Arc<Self>,
        ctx: &SyncContext,
        target_device_id: &str,
        show_secret: bool,
    ) -> Result<UnifiedRemovalOutcome, SyncError> {
        self.remove_machine_with_stop_before(ctx, target_device_id, show_secret, None)
    }

    /// Like [`Self::remove_machine`], optionally pausing right before `stop_before` (persisting
    /// `rotation_pending = true` on disk) so crash/interruption tests can deterministically verify
    /// resumption from EVERY step of the 5-step state machine.
    pub fn remove_machine_with_stop_before(
        self: &Arc<Self>,
        ctx: &SyncContext,
        target_device_id: &str,
        show_secret: bool,
        stop_before: Option<RemovalRotationStep>,
    ) -> Result<UnifiedRemovalOutcome, SyncError> {
        let home = self.store_access.home()?;

        // If an identical removal is already persisted and pending, resume it directly without
        // asking for presence a second time.
        if let Some(existing) = load_removal_state(&home) {
            if existing.target_device_id == target_device_id
                && existing.step != RemovalRotationStep::Done
            {
                return self.advance_removal_state(ctx, show_secret, stop_before);
            }
        }

        // Validate target and confirm presence BEFORE mutating anything.
        let mut device_label = target_device_id.to_owned();
        self.store_access
            .with_vault_locked(&mut |_home, store, identity, _sink, _lock| {
                let own_id = identity.device_id().to_string();
                if target_device_id == own_id {
                    return Err(SyncError::Vault(
                        DeviceSyncError::DeviceNotApproved.code().to_owned(),
                    ));
                }
                if let Ok(parsed) = target_device_id.parse() {
                    if let Some(device) = store
                        .get_device(parsed)
                        .map_err(|error| SyncError::Vault(error.to_string()))?
                    {
                        if !device.name.trim().is_empty() {
                            device_label = device.name;
                        }
                    }
                }
                Ok(())
            })?;

        self.store_access
            .presence()
            .confirm(
                &format!("remove synced machine {device_label}"),
                DEFAULT_PRESENCE_TIMEOUT,
            )
            .map_err(|_| SyncError::Vault(DeviceSyncError::PresenceDenied.code().to_owned()))?;

        let now = now_ms_u64();
        let initial = RemovalRotationState {
            target_device_id: target_device_id.to_owned(),
            browser_device_id: Some(target_device_id.to_owned()),
            step: RemovalRotationStep::PullAndMerge,
            rotation_pending: true,
            new_key_id: None,
            recovery_secret_changed: false,
            rotated_items: Vec::new(),
            revoked_principals: Vec::new(),
            last_error: None,
            started_at_ms: now,
            updated_at_ms: now,
        };
        save_removal_state(&home, &initial).map_err(SyncError::local)?;
        self.advance_removal_state(ctx, show_secret, stop_before)
    }

    /// Resumes any persisted pending machine removal & key rotation from `<vault_home>/removal-rotation.json`.
    pub fn resume_pending_removal(
        self: &Arc<Self>,
        ctx: &SyncContext,
        show_secret: bool,
    ) -> Result<Option<UnifiedRemovalOutcome>, SyncError> {
        let home = self.store_access.home()?;
        let Some(state) = load_removal_state(&home) else {
            return Ok(None);
        };
        if state.step == RemovalRotationStep::Done {
            clear_removal_state(&home).map_err(SyncError::local)?;
            return Ok(None);
        }
        self.advance_removal_state(ctx, show_secret, None).map(Some)
    }

    fn ensure_vault_shared_context(self: &Arc<Self>, ctx: &SyncContext) -> SyncContext {
        let Some(shared) = &ctx.shared else {
            return ctx.clone();
        };
        if shared
            .extra_known_collections()
            .iter()
            .any(|col| col == VAULT_COLLECTION)
        {
            return ctx.clone();
        }
        let mut wrapped = ctx.clone();
        wrapped.shared = Some(Arc::new(VaultAwareSharedBackend::new(
            Arc::clone(shared),
            Arc::clone(self),
        )));
        wrapped
    }

    fn advance_removal_state(
        self: &Arc<Self>,
        ctx: &SyncContext,
        show_secret: bool,
        stop_before: Option<RemovalRotationStep>,
    ) -> Result<UnifiedRemovalOutcome, SyncError> {
        let home = self.store_access.home()?;
        let mut state = load_removal_state(&home).ok_or_else(|| {
            SyncError::Local("no persisted machine removal state found to resume".into())
        })?;
        let ctx = self.ensure_vault_shared_context(ctx);
        let mut captured_recovery_secret: Option<String> = None;

        loop {
            if stop_before == Some(state.step) {
                state.rotation_pending = state.step != RemovalRotationStep::Done;
                state.updated_at_ms = now_ms_u64();
                save_removal_state(&home, &state).map_err(SyncError::local)?;
                return Ok(outcome_from_state(&state, captured_recovery_secret));
            }

            match state.step {
                RemovalRotationStep::PullAndMerge => {
                    let sync_state = ctx.state()?;
                    if sync_state.config()?.enabled {
                        match engine::pull_and_apply_once(&ctx) {
                            Ok(_) => {
                                state.last_error = None;
                            }
                            Err(SyncError::KeyChanged) => {
                                if keys::follow_key_change(&ctx).unwrap_or(false) {
                                    if let Err(err) = engine::pull_and_apply_once(&ctx) {
                                        state.last_error = Some(err.to_string());
                                        state.rotation_pending = true;
                                    }
                                } else {
                                    state.last_error = Some(SyncError::KeyChanged.to_string());
                                    state.rotation_pending = true;
                                }
                            }
                            Err(err) => {
                                // Server down or unavailable: never delay local revocation!
                                // Record error and proceed immediately to RevokeLocally + VaultRekey.
                                state.last_error = Some(err.to_string());
                                state.rotation_pending = true;
                            }
                        }
                    }
                    state.step = RemovalRotationStep::RevokeLocally;
                    state.updated_at_ms = now_ms_u64();
                    save_removal_state(&home, &state).map_err(SyncError::local)?;
                }

                RemovalRotationStep::RevokeLocally => {
                    let target = state.target_device_id.clone();
                    let mut revoked_result = None;
                    self.store_access.with_vault_locked(
                        &mut |vault_home, store, identity, sink, lock| {
                            match revoke_device_only_with_lock(
                                store,
                                sink,
                                vault_home,
                                identity,
                                &target,
                                "unified_machine_removal",
                                lock,
                            ) {
                                Ok(res) => {
                                    revoked_result = Some(res);
                                    Ok(())
                                }
                                // A browser-only device not enrolled in the vault still proceeds
                                // through browser-sync device deletion and key rotation.
                                Err(DeviceSyncError::DeviceNotApproved)
                                    if target != identity.device_id().to_string() =>
                                {
                                    Ok(())
                                }
                                Err(error) => Err(SyncError::Vault(error.code().to_owned())),
                            }
                        },
                    )?;
                    if let Some(res) = revoked_result {
                        if !res.rotated_items.is_empty() {
                            state.rotated_items = res.rotated_items;
                        }
                        if !res.revoked_principals.is_empty() {
                            state.revoked_principals = res.revoked_principals;
                        }
                    }
                    ferryx_vault::auto_sync::mark_device_removed_in_links(
                        &home,
                        &state.target_device_id,
                    );
                    state.step = RemovalRotationStep::VaultRekey;
                    state.updated_at_ms = now_ms_u64();
                    save_removal_state(&home, &state).map_err(SyncError::local)?;
                }

                RemovalRotationStep::VaultRekey => {
                    let target = state.target_device_id.clone();
                    self.store_access.with_vault_locked(
                        &mut |_vault_home, store, identity, _sink, lock| {
                            let active_ids =
                                rekey_store_to_active_devices_with_lock(store, identity, lock)
                                    .map_err(|error| SyncError::Vault(error.code().to_owned()))?;
                            if active_ids.iter().any(|id| id == &target) {
                                return Err(SyncError::Vault(
                                    "revoked device remained active after vault rekey".into(),
                                ));
                            }
                            let _ = clear_all_recorded_recipients(store);
                            Ok(())
                        },
                    )?;
                    state.step = RemovalRotationStep::RotateSyncKey;
                    state.updated_at_ms = now_ms_u64();
                    save_removal_state(&home, &state).map_err(SyncError::local)?;
                }

                RemovalRotationStep::RotateSyncKey => {
                    let sync_state = ctx.state()?;
                    let config = sync_state.config()?;
                    if !config.enabled {
                        state.step = RemovalRotationStep::Done;
                        state.rotation_pending = false;
                        state.recovery_secret_changed = false;
                        state.last_error = None;
                        state.updated_at_ms = now_ms_u64();
                        clear_removal_state(&home).map_err(SyncError::local)?;
                        return Ok(outcome_from_state(&state, None));
                    }

                    let meta = match ctx.server.meta() {
                        Ok(meta) => meta,
                        Err(err) if err.is_transient() => {
                            state.rotation_pending = true;
                            state.last_error = Some(err.to_string());
                            state.updated_at_ms = now_ms_u64();
                            save_removal_state(&home, &state).map_err(SyncError::local)?;
                            return Ok(outcome_from_state(&state, None));
                        }
                        Err(err) => return Err(err),
                    };

                    // Crash recovery: if we already installed `state.new_key_id` on the server
                    // before crashing prior to advancing to `ReuploadAll`, reuse it rather than
                    // rotating a second time.
                    let existing_new_key = state.new_key_id.as_deref().and_then(|expected_id| {
                        if meta.key_id.as_deref() != Some(expected_id) {
                            return None;
                        }
                        ctx.key_slot
                            .load(&meta.account_id)
                            .ok()
                            .flatten()
                            .filter(|k| k.key_id() == expected_id)
                    });

                    let new_key = if let Some(key) = existing_new_key {
                        key
                    } else {
                        // If another peer rotated the sync key while this machine was offline,
                        // adopt that key first (failing closed on error) so we can pull and apply
                        // any revocations written under it before sealing our replacement key.
                        if meta.key_id.is_some()
                            && meta.key_id.as_deref() != Some(config.key_id.as_str())
                        {
                            if let Err(err) = keys::follow_key_change(&ctx) {
                                if err.is_transient() {
                                    state.rotation_pending = true;
                                    state.last_error = Some(err.to_string());
                                    state.updated_at_ms = now_ms_u64();
                                    save_removal_state(&home, &state).map_err(SyncError::local)?;
                                    return Ok(outcome_from_state(&state, None));
                                }
                                return Err(err);
                            }
                        }
                        let old_key = ctx
                            .key_slot
                            .load(&meta.account_id)?
                            .filter(|k| meta.key_id.as_deref() == Some(k.key_id().as_str()));

                        // Pre-seal revocation fence: pull any peer revocations under the old key
                        // BEFORE rotating, failing closed on error so any device another peer
                        // revoked is always revoked here before `put_key` wipes server records.
                        if let Some(ref old_key) = old_key {
                            if let Err(err) =
                                self.pull_and_apply_revocations(ctx.server.as_ref(), old_key)
                            {
                                if err.is_transient() {
                                    state.rotation_pending = true;
                                    state.last_error = Some(err.to_string());
                                    state.updated_at_ms = now_ms_u64();
                                    save_removal_state(&home, &state).map_err(SyncError::local)?;
                                    return Ok(outcome_from_state(&state, None));
                                }
                                return Err(err);
                            }
                        }

                        // Remove the device from the account server's device list.
                        let browser_dev = state
                            .browser_device_id
                            .as_deref()
                            .unwrap_or(&state.target_device_id);
                        if let Err(err) = ctx.server.delete_device(browser_dev) {
                            if err.is_transient() {
                                state.rotation_pending = true;
                                state.last_error = Some(err.to_string());
                                state.updated_at_ms = now_ms_u64();
                                save_removal_state(&home, &state).map_err(SyncError::local)?;
                                return Ok(outcome_from_state(&state, None));
                            }
                            return Err(err);
                        }

                        // Rotate the account sync key (atomically wipes ALL records on the server).
                        let fresh = SyncKey::generate();
                        match ctx.server.put_key(meta.key_id.as_deref(), &fresh.key_id()) {
                            Ok(_) => {}
                            Err(err) if err.is_transient() => {
                                state.rotation_pending = true;
                                state.last_error = Some(err.to_string());
                                state.updated_at_ms = now_ms_u64();
                                save_removal_state(&home, &state).map_err(SyncError::local)?;
                                return Ok(outcome_from_state(&state, None));
                            }
                            Err(err) => return Err(err),
                        }
                        ctx.key_slot.store(&meta.account_id, &fresh)?;
                        sync_state.forget_server()?;
                        let next_config = SyncConfig {
                            key_id: fresh.key_id(),
                            cursor: 0,
                            last_sync_at: None,
                            ..sync_state.config()?
                        };
                        sync_state.set_config(&next_config)?;
                        if let Some(shared) = &ctx.shared {
                            let _ = shared.sync_key_id_or_reset(&next_config.key_id)?;
                        }
                        let _ = clear_chunk_staging(&home);
                        if let Err(err) = ctx
                            .server
                            .put_device(&next_config.device_id, &next_config.device_name)
                        {
                            if err.is_transient() {
                                state.new_key_id = Some(fresh.key_id());
                                state.recovery_secret_changed = true;
                                state.rotation_pending = true;
                                state.last_error = Some(err.to_string());
                                state.updated_at_ms = now_ms_u64();
                                save_removal_state(&home, &state).map_err(SyncError::local)?;
                                return Ok(outcome_from_state(&state, None));
                            }
                            return Err(err);
                        }
                        fresh
                    };

                    // Publish our signed device introduction (carrying the target revocation) under
                    // `new_key` BEFORE uploading sealed `keys/{peer}` copies, so any peer adopting
                    // `new_key` in the window before `ReuploadAll` immediately sees the revocation
                    // and can never seal `new_key` to the removed device.
                    if let Err(err) = self.upload_own_device_intro(ctx.server.as_ref(), &new_key) {
                        if err.is_transient() {
                            state.new_key_id = Some(new_key.key_id());
                            state.recovery_secret_changed = true;
                            state.rotation_pending = true;
                            state.last_error = Some(err.to_string());
                            state.updated_at_ms = now_ms_u64();
                            save_removal_state(&home, &state).map_err(SyncError::local)?;
                            return Ok(outcome_from_state(&state, None));
                        }
                        return Err(err);
                    }

                    // Seal the new sync key ONLY to active, unrevoked vault devices after applying
                    // all known revocations, and upload the sealed copies to `keys`.
                    let sealed = self.seal_sync_key_with_revocation_fence(
                        &meta.account_id,
                        &new_key,
                        None,
                        None,
                        &[],
                    )?;
                    if let Err(err) = upload_sealed_keys(&ctx, &new_key.key_id(), &sealed) {
                        if err.is_transient() {
                            state.new_key_id = Some(new_key.key_id());
                            state.recovery_secret_changed = true;
                            state.rotation_pending = true;
                            state.last_error = Some(err.to_string());
                            state.updated_at_ms = now_ms_u64();
                            save_removal_state(&home, &state).map_err(SyncError::local)?;
                            return Ok(outcome_from_state(&state, None));
                        }
                        return Err(err);
                    }

                    if show_secret {
                        captured_recovery_secret = Some(new_key.recovery_secret());
                    }
                    state.new_key_id = Some(new_key.key_id());
                    state.recovery_secret_changed = true;
                    state.last_error = None;
                    state.step = RemovalRotationStep::ReuploadAll;
                    state.updated_at_ms = now_ms_u64();
                    save_removal_state(&home, &state).map_err(SyncError::local)?;
                }

                RemovalRotationStep::ReuploadAll => match engine::sync_once(&ctx) {
                    Ok(_) => {
                        if show_secret && captured_recovery_secret.is_none() {
                            let config = ctx.state()?.config()?;
                            if let Ok(Some(key)) = ctx.key_slot.load(&config.account_id) {
                                if state.new_key_id.as_deref() == Some(key.key_id().as_str()) {
                                    captured_recovery_secret = Some(key.recovery_secret());
                                }
                            }
                        }
                        state.step = RemovalRotationStep::Done;
                        state.rotation_pending = false;
                        state.last_error = None;
                        state.updated_at_ms = now_ms_u64();
                        clear_removal_state(&home).map_err(SyncError::local)?;
                        return Ok(outcome_from_state(&state, captured_recovery_secret));
                    }
                    Err(err) if err.is_transient() => {
                        state.rotation_pending = true;
                        state.last_error = Some(err.to_string());
                        state.updated_at_ms = now_ms_u64();
                        save_removal_state(&home, &state).map_err(SyncError::local)?;
                        return Ok(outcome_from_state(&state, captured_recovery_secret));
                    }
                    Err(err) => return Err(err),
                },

                RemovalRotationStep::Done => {
                    state.rotation_pending = false;
                    clear_removal_state(&home).map_err(SyncError::local)?;
                    return Ok(outcome_from_state(&state, captured_recovery_secret));
                }
            }
        }
    }
}

fn outcome_from_state(
    state: &RemovalRotationState,
    new_recovery_secret: Option<String>,
) -> UnifiedRemovalOutcome {
    let locally_revoked = matches!(
        state.step,
        RemovalRotationStep::VaultRekey
            | RemovalRotationStep::RotateSyncKey
            | RemovalRotationStep::ReuploadAll
            | RemovalRotationStep::Done
    );
    UnifiedRemovalOutcome {
        target_device_id: state.target_device_id.clone(),
        step: state.step,
        locally_revoked,
        rotation_pending: state.rotation_pending && state.step != RemovalRotationStep::Done,
        recovery_secret_changed: state.recovery_secret_changed,
        new_recovery_secret,
        confirm_text: REMOVE_MACHINE_CONFIRM_TEXT.to_owned(),
        rotated_items: state.rotated_items.clone(),
        revoked_principals: state.revoked_principals.clone(),
        last_error: state.last_error.clone(),
    }
}

fn upload_sealed_keys(
    ctx: &SyncContext,
    key_id: &str,
    copies: &[SealedSyncKey],
) -> Result<(), SyncError> {
    if copies.is_empty() {
        return Ok(());
    }
    let state = ctx.state()?;
    let mut records = Vec::with_capacity(copies.len());
    let mut digests = BTreeMap::new();
    for copy in copies {
        let id = copy.recipient_device_id.clone();
        let (expected_version, _) = state.mirror(KEYS, &id)?.unwrap_or((0, String::new()));
        let blob = serde_json::to_vec(copy).map_err(SyncError::local)?;
        let digest =
            sha256_hex(format!("{}\0{}", copy.key_id, copy.recipient_device_id).as_bytes());
        digests.insert(id.clone(), digest);
        records.push(SyncWrite {
            collection: KEYS.to_string(),
            id,
            expected_version,
            ciphertext: BASE64.encode(blob),
        });
    }
    match ctx.server.write(key_id, &SyncWriteBatch { records }) {
        Ok(result) => {
            for written in result.written {
                let digest = digests.get(&written.id).cloned().unwrap_or_default();
                state.set_mirror(KEYS, &written.id, written.version, &digest)?;
            }
            Ok(())
        }
        Err(WriteFailure::Conflict(conflicts)) => {
            for (collection, id, version) in conflicts {
                let _ = state.set_mirror(&collection, &id, version, "");
            }
            Err(SyncError::Conflict)
        }
        Err(WriteFailure::Other(error)) => Err(error),
    }
}

fn pull_device_intros_from_server(
    server: &dyn SyncServer,
    key: &SyncKey,
) -> Result<Vec<VaultDeviceIntroV1>, SyncError> {
    let mut cursor = 0i64;
    let mut intros = Vec::new();
    loop {
        let page = server.changes(cursor, FEED_PAGE)?;
        for change in &page.changes {
            if change.collection != VAULT_COLLECTION {
                continue;
            }
            let Ok(blob) = BASE64.decode(change.ciphertext.as_bytes()) else {
                continue;
            };
            let Ok(plaintext) =
                open_record(key, &change.collection, &change.id, change.version, &blob)
            else {
                continue;
            };
            let Ok(envelope) = serde_json::from_slice::<VaultMailboxEnvelope>(&plaintext) else {
                continue;
            };
            if verify_envelope_record_id(key, &change.id, &envelope).is_err() {
                continue;
            }
            if let VaultMailboxEnvelope::Device { intro, .. } = envelope {
                intros.push(intro);
            }
        }
        cursor = page.cursor.max(cursor);
        if !page.more {
            break;
        }
    }
    Ok(intros)
}

fn apply_device_intros_fixed_point(
    store: &mut Store<'_>,
    sink: Option<&dyn AuditSink>,
    home: &Path,
    identity: &Identity,
    intros: &[VaultDeviceIntroV1],
    peers_seen: &mut BTreeSet<String>,
    lock: &VaultStoreLockGuard,
) -> Result<bool, SyncError> {
    if intros.is_empty() {
        return Ok(false);
    }
    let own_id = identity.device_id().to_string();
    let mut remaining: Vec<&VaultDeviceIntroV1> = intros
        .iter()
        .filter(|intro| intro.sender_device_id != own_id)
        .collect();
    let mut any_changed = false;
    let Some(sink) = sink else {
        // Without a writable audit sink, we cannot record `DeviceAdded`/`DeviceRevoked` entries;
        // fail closed so device trust state is never mutated unaudited.
        if !remaining.is_empty() {
            return Err(SyncError::Vault("VAULT_AUDIT_ERROR".into()));
        }
        return Ok(false);
    };

    loop {
        let mut next_remaining = Vec::new();
        let mut progressed = false;
        for intro in remaining {
            match apply_device_introduction_with_lock(store, sink, home, identity, intro, lock) {
                Ok(res) => {
                    peers_seen.insert(intro.sender_device_id.clone());
                    if res.added > 0 || res.revoked > 0 {
                        any_changed = true;
                        progressed = true;
                    }
                }
                Err(DeviceSyncError::DeviceNotApproved) => {
                    next_remaining.push(intro);
                }
                Err(DeviceSyncError::SignatureInvalid | DeviceSyncError::InvalidRecord) => {
                    tracing::warn!("ignoring invalid vault device introduction in account mailbox");
                }
                Err(error) => return Err(SyncError::Vault(error.code().to_owned())),
            }
        }
        if !progressed || next_remaining.is_empty() {
            break;
        }
        remaining = next_remaining;
    }

    Ok(any_changed)
}

fn try_reassemble_manifest(
    manifest: &StagedManifest,
    chunks: &mut BTreeMap<String, StagedChunkData>,
    key: &SyncKey,
    server: &dyn SyncServer,
) -> Result<Option<SyncItemRecord>, SyncError> {
    if manifest.chunk_ids.is_empty()
        || manifest.chunk_ids.len() > MAX_MANIFEST_CHUNKS
        || manifest.total_bytes == 0
    {
        tracing::warn!("ignoring malformed vault chunk manifest");
        return Ok(None);
    }
    let total_chunks = u32::try_from(manifest.chunk_ids.len()).map_err(SyncError::local)?;
    let mut assembled = Vec::with_capacity(manifest.total_bytes);

    for (idx, chunk_id) in manifest.chunk_ids.iter().enumerate() {
        let chunk_index = u32::try_from(idx).map_err(SyncError::local)?;
        let expected_id =
            vault_chunk_record_id(key, &manifest.item_id, &manifest.sha256, chunk_index);
        if chunk_id != &expected_id {
            tracing::warn!("ignoring vault chunk manifest with mismatched chunk HMAC id");
            return Ok(None);
        }

        if !chunks.contains_key(chunk_id) {
            // Fetch missing chunk on demand from the server (handles cross-page or restart cases).
            if let Some(change) = server.record(VAULT_COLLECTION, chunk_id)? {
                let blob = BASE64
                    .decode(change.ciphertext.as_bytes())
                    .map_err(SyncError::local)?;
                let plaintext = open_record(key, VAULT_COLLECTION, chunk_id, change.version, &blob)
                    .map_err(SyncError::local)?;
                let env: VaultMailboxEnvelope =
                    serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
                verify_envelope_record_id(key, chunk_id, &env)?;
                if let VaultMailboxEnvelope::Chunk {
                    item_id,
                    sha256,
                    chunk_index: fetched_idx,
                    total_chunks: fetched_total,
                    data_b64,
                    ..
                } = env
                {
                    chunks.insert(
                        chunk_id.clone(),
                        StagedChunkData {
                            item_id,
                            sha256,
                            chunk_index: fetched_idx,
                            total_chunks: fetched_total,
                            data_b64,
                        },
                    );
                }
            }
        }

        let Some(chunk) = chunks.get(chunk_id) else {
            return Ok(None);
        };
        if chunk.item_id != manifest.item_id
            || chunk.sha256 != manifest.sha256
            || chunk.chunk_index != chunk_index
            || chunk.total_chunks != total_chunks
        {
            tracing::warn!("ignoring vault chunk whose metadata disagrees with manifest");
            return Ok(None);
        }
        let raw = BASE64
            .decode(chunk.data_b64.as_bytes())
            .map_err(SyncError::local)?;
        assembled.extend_from_slice(&raw);
    }

    if assembled.len() != manifest.total_bytes || sha256_hex(&assembled) != manifest.sha256 {
        tracing::warn!("discarding reassembled vault item with SHA-256 or length mismatch");
        return Ok(None);
    }
    let record: SyncItemRecord = serde_json::from_slice(&assembled).map_err(SyncError::local)?;
    if record.id != manifest.item_id {
        tracing::warn!("discarding reassembled vault item whose id disagrees with manifest");
        return Ok(None);
    }
    Ok(Some(record))
}

/// [`SharedSyncBackend`] decorator plugging the encrypted `vault` account mailbox into Todo 10's
/// daemon-only cursor, `sync_mirror` (`registry.sqlite`), shared long-poll feed, and write-conflict
/// retry loop.
pub struct VaultAwareSharedBackend {
    inner: Arc<dyn SharedSyncBackend>,
    mailbox: Arc<VaultAccountMailbox>,
}

impl VaultAwareSharedBackend {
    #[must_use]
    pub fn new(inner: Arc<dyn SharedSyncBackend>, mailbox: Arc<VaultAccountMailbox>) -> Self {
        Self { inner, mailbox }
    }

    fn vault_active(&self) -> bool {
        self.mailbox.is_vault_ready() && self.mailbox.is_enabled_for_browser_sync(true)
    }
}

impl SharedSyncBackend for VaultAwareSharedBackend {
    fn load_daemon_sync_meta(&self) -> Result<DaemonSyncMeta, SyncError> {
        self.inner.load_daemon_sync_meta()
    }

    fn sync_key_id_or_reset(&self, key_id: &str) -> Result<bool, SyncError> {
        let reset = self.inner.sync_key_id_or_reset(key_id)?;
        if reset {
            if let Ok(home) = self.mailbox.home() {
                let _ = clear_chunk_staging(&home);
            }
        }
        Ok(reset)
    }

    fn get_mirror(
        &self,
        collection: &str,
        record_id: &str,
    ) -> Result<Option<(i64, String)>, SyncError> {
        self.inner.get_mirror(collection, record_id)
    }

    fn set_mirror(
        &self,
        collection: &str,
        record_id: &str,
        version: i64,
        hash: &str,
        updated_at: i64,
    ) -> Result<(), SyncError> {
        self.inner
            .set_mirror(collection, record_id, version, hash, updated_at)
    }

    fn commit_daemon_pull(
        &self,
        mirrors: &[DaemonSyncMirrorEntry],
        new_cursor: i64,
        newly_unseen: &BTreeMap<String, i64>,
        replayed_collections: &[String],
    ) -> Result<(), SyncError> {
        self.inner
            .commit_daemon_pull(mirrors, new_cursor, newly_unseen, replayed_collections)
    }

    fn record_daemon_sync_time(&self, synced_at_ms: i64) -> Result<(), SyncError> {
        self.inner.record_daemon_sync_time(synced_at_ms)
    }

    fn read_shared_state(&self) -> Result<SharedBrowserState, SyncError> {
        self.inner.read_shared_state()
    }

    fn merge_remote_batch(&self, batch: &SharedSyncBatch, now_ms: i64) -> Result<bool, SyncError> {
        self.inner.merge_remote_batch(batch, now_ms)
    }

    fn reconcile_stale_offline_pull(
        &self,
        remote: &SharedBrowserState,
        last_sync_at: i64,
        now_ms: i64,
    ) -> Result<(bool, SharedSyncBatch), SyncError> {
        self.inner
            .reconcile_stale_offline_pull(remote, last_sync_at, now_ms)
    }

    fn prune_expired_tombstones(&self, now_ms: i64) -> Result<usize, SyncError> {
        self.inner.prune_expired_tombstones(now_ms)
    }

    fn extra_known_collections(&self) -> Vec<String> {
        let mut collections = self.inner.extra_known_collections();
        if self.vault_active() && !collections.iter().any(|c| c == VAULT_COLLECTION) {
            collections.push(VAULT_COLLECTION.to_string());
        }
        collections
    }

    fn apply_extra_record(
        &self,
        collection: &str,
        id: &str,
        version: i64,
        plaintext: &[u8],
    ) -> Result<bool, SyncError> {
        if collection == VAULT_COLLECTION {
            return Ok(false);
        }
        self.inner
            .apply_extra_record(collection, id, version, plaintext)
    }

    fn apply_extra_batch(
        &self,
        records: &[(String, String, i64, Vec<u8>)],
        key: &SyncKey,
        server: &dyn SyncServer,
    ) -> Result<bool, SyncError> {
        let mut vault_records = Vec::new();
        let mut other_records = Vec::new();
        for entry in records {
            if entry.0 == VAULT_COLLECTION {
                vault_records.push(entry.clone());
            } else {
                other_records.push(entry.clone());
            }
        }
        let mut changed = false;
        if !other_records.is_empty() {
            changed |= self.inner.apply_extra_batch(&other_records, key, server)?;
        }
        if !vault_records.is_empty() && self.vault_active() {
            let _guard = ferryx_vault::auto_sync::enter_account_pull_guard();
            changed |= self
                .mailbox
                .apply_pulled_records(&vault_records, key, server)?;
        }
        Ok(changed)
    }

    fn collect_extra_outbound(
        &self,
        key: &SyncKey,
    ) -> Result<Vec<(String, String, Vec<u8>)>, SyncError> {
        let mut out = self.inner.collect_extra_outbound(key)?;
        if self.vault_active() {
            out.extend(self.mailbox.collect_outbound_records(key)?);
        }
        Ok(out)
    }

    fn clear_collection_mirror(&self, collection: &str) -> Result<usize, SyncError> {
        self.inner.clear_collection_mirror(collection)
    }

    fn pull_and_apply_revocations(
        &self,
        server: &dyn SyncServer,
        key: &SyncKey,
    ) -> Result<(), SyncError> {
        if !self.mailbox.is_vault_ready() {
            return Ok(());
        }
        self.mailbox.pull_and_apply_revocations(server, key)
    }

    fn seal_sync_key_fenced(
        &self,
        account_id: &str,
        key: &SyncKey,
        server: &dyn SyncServer,
    ) -> Result<Option<Vec<SealedSyncKey>>, SyncError> {
        if !self.mailbox.is_vault_ready() {
            return Ok(None);
        }
        // Always pull and apply peer revocations under `key` before sealing — even when
        // `vault.accountSync` is disabled on this machine — so a peer can never seal a sync key
        // to a device another machine revoked.
        self.mailbox
            .seal_sync_key_with_revocation_fence(account_id, key, Some(server), Some(key), &[])
            .map(Some)
    }

    fn upload_device_intro(&self, server: &dyn SyncServer, key: &SyncKey) -> Result<(), SyncError> {
        if !self.mailbox.is_vault_ready() {
            return Ok(());
        }
        self.mailbox.upload_own_device_intro(server, key)
    }

    fn record_unseen_collection_for_replay(
        &self,
        collection: &str,
        seq: i64,
    ) -> Result<(), SyncError> {
        self.inner
            .record_unseen_collection_for_replay(collection, seq)
    }

    fn on_extra_sync_committed(
        &self,
        uploaded: usize,
        pulled: usize,
        synced_at_ms: i64,
    ) -> Result<(), SyncError> {
        self.inner
            .on_extra_sync_committed(uploaded, pulled, synced_at_ms)?;
        if self.vault_active() {
            let _ = self.mailbox.record_sync_committed(synced_at_ms);
        }
        Ok(())
    }
}

#[cfg(test)]
mod recorded_recipients_tests {
    use super::*;
    use keyferryx_core::identity::{load_for_broker, DeviceId, MemoryStore};

    fn open_test_store() -> (tempfile::TempDir, Identity) {
        let dir = tempfile::tempdir().expect("tempdir");
        let id_store = MemoryStore::default();
        let identity = load_for_broker(&id_store, DeviceId::new()).expect("identity");
        (dir, identity)
    }

    #[test]
    fn consolidated_recipients_roundtrip_dedups_and_clears() {
        let (dir, identity) = open_test_store();
        let mut store = open_authorized_store(dir.path(), &identity).expect("open store");

        let mut cache = RecordedRecipientsCache::load(&store);
        assert!(!cache.consolidated);
        cache.record(
            "item-1",
            3,
            "dev-a",
            &["dev-b".into(), "dev-a".into(), "dev-b".into()],
        );
        cache.record("item-2", 7, "dev-b", &["dev-c".into()]);
        cache.flush(&mut store).expect("flush");
        assert!(cache.consolidated);
        assert!(!cache.dirty);

        // Reloading reads from the single consolidated meta key.
        let mut reloaded = RecordedRecipientsCache::load(&store);
        assert!(reloaded.consolidated);
        let r1 = reloaded.get(&store, "item-1").expect("item-1");
        assert_eq!(r1.version, 3);
        assert_eq!(r1.writer_device_id, "dev-a");
        assert_eq!(
            r1.recipient_device_ids,
            vec!["dev-a".to_string(), "dev-b".to_string()]
        );
        assert!(reloaded.get(&store, "missing").is_none());

        // Recording the identical entry leaves cache clean (no redundant write).
        reloaded.record("item-1", 3, "dev-a", &["dev-b".into(), "dev-a".into()]);
        assert!(!reloaded.dirty);

        // Clearing writes a single authoritative empty map.
        clear_all_recorded_recipients(&mut store).expect("clear");
        let mut after_clear = RecordedRecipientsCache::load(&store);
        assert!(after_clear.consolidated);
        assert!(after_clear.get(&store, "item-1").is_none());
        assert!(after_clear.get(&store, "item-2").is_none());
    }

    #[test]
    fn legacy_per_item_keys_fallback_and_clear_supersedes_them() {
        let (dir, identity) = open_test_store();
        let mut store = open_authorized_store(dir.path(), &identity).expect("open store");

        let legacy = RecordedRecipients {
            version: 2,
            writer_device_id: "dev-legacy".into(),
            recipient_device_ids: vec!["dev-1".into(), "dev-2".into()],
        };
        let bytes = serde_json::to_vec(&legacy).expect("serialize");
        store
            .set_meta(&legacy_recipients_meta_key("legacy-item"), &bytes)
            .expect("seed legacy meta");

        // Pre-upgrade store reads legacy per-item keys transparently.
        let mut cache = RecordedRecipientsCache::load(&store);
        assert!(!cache.consolidated);
        assert_eq!(cache.get(&store, "legacy-item"), Some(&legacy));

        // Clearing once via the consolidated key immediately supersedes legacy entries.
        clear_all_recorded_recipients(&mut store).expect("clear");
        let mut after_clear = RecordedRecipientsCache::load(&store);
        assert!(after_clear.consolidated);
        assert!(after_clear.get(&store, "legacy-item").is_none());
    }

    #[test]
    fn corrupt_consolidated_meta_recovers_cleanly() {
        let (dir, identity) = open_test_store();
        let mut store = open_authorized_store(dir.path(), &identity).expect("open store");
        store
            .set_meta(MAILBOX_RECIPIENTS_MAP_KEY, b"{not valid json")
            .expect("seed corrupt meta");

        let mut cache = RecordedRecipientsCache::load(&store);
        assert!(!cache.consolidated);
        cache.record("item-recovered", 1, "dev-a", &["dev-a".into()]);
        cache.flush(&mut store).expect("overwrite corrupt meta");

        let mut reloaded = RecordedRecipientsCache::load(&store);
        assert!(reloaded.consolidated);
        assert!(reloaded.get(&store, "item-recovered").is_some());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_recorded_recipients_batch_2000() {
        let (dir, identity) = open_test_store();
        let mut store = open_authorized_store(dir.path(), &identity).expect("open store");
        let count = 2_000usize;
        let recipients = vec!["dev-a".to_string(), "dev-b".to_string()];

        let t0 = std::time::Instant::now();
        let mut cache = RecordedRecipientsCache::load(&store);
        for i in 0..count {
            cache.record(&format!("item-{i:05}"), 1, "dev-a", &recipients);
        }
        cache.flush(&mut store).expect("flush");
        let save_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = std::time::Instant::now();
        let mut reloaded = RecordedRecipientsCache::load(&store);
        let mut hits = 0usize;
        for i in 0..count {
            if reloaded.get(&store, &format!("item-{i:05}")).is_some() {
                hits += 1;
            }
        }
        let load_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits, count);

        let t2 = std::time::Instant::now();
        clear_all_recorded_recipients(&mut store).expect("clear");
        let clear_ms = t2.elapsed().as_secs_f64() * 1000.0;

        println!(
            "10WH_BENCH vault_account_mailbox n={count} save_ms={save_ms:.2} load_ms={load_ms:.2} clear_ms={clear_ms:.2}"
        );
    }
}
