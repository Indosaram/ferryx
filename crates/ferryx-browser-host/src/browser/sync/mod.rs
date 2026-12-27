//! End-to-end encrypted browser sync: bookmarks and folders, history, open Spaces and tabs, and
//! browser settings. Saved passwords sync through the vault's own device sync
//! (`vault::device_sync`) and are not handled here; cookies and extensions are not synced.
//! `docs/browser/SYNC.md` is the design document.
//!
//! * [`crypto`]: the per-account sync key, record AEAD, recovery secret.
//! * [`model`] / [`merge`]: plaintext record shapes and the merge rules.
//! * [`state`]: this device's cursor, mirror and settings clocks.
//! * [`transport`]: the account service client, the vault key broker, the local key slot.
//! * [`engine`]: one sync cycle; [`keys`]: turning sync on, joining, recovery, reset.
//!
//! Everything here blocks (SQLite, keystore, HTTP through a runtime handle): call it through
//! `ferryx_foundation::blocking::run_blocking`.

pub use ferryx_browser::browser::sync::{crypto, merge, model, shared_merge, state};
pub use ferryx_browser::browser::sync::{now_ms, SyncError, SyncReport};
pub mod engine;
pub mod keys;
pub mod lock;
pub mod transport;

#[cfg(test)]
mod e2e_tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::browser::library::BrowserLibrary;
use model::{SharedBrowserState, SharedSyncBatch};

pub use lock::SyncLockFile;
pub use transport::{InProcessVaultOwner, KeyBroker, KeySlot, SyncServer};

/// Daemon-only sync metadata persisted in `<data>/browser/registry.sqlite` (`sync_meta` +
/// `sync_unseen_collections`).
///
/// Separate from `state.sqlite` so older app builds sharing `state.sqlite` cannot advance this
/// cursor past collections they do not know (`profiles`, `spaces`, `folders`, `sharedTabs`, and
/// `vault` in Todo 12).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSyncMeta {
    pub daemon_cursor: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_key_id: Option<String>,
    #[serde(default)]
    pub sync_opt_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_account_id: Option<String>,
    #[serde(default)]
    pub sync_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unseen_collection_seq: BTreeMap<String, i64>,
}

/// One row of the daemon-only `sync_mirror` table inside `<data>/browser/registry.sqlite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSyncMirrorEntry {
    pub collection: String,
    pub record_id: String,
    pub version: i64,
    pub hash: String,
    pub updated_at: i64,
}

/// Daemon-only storage backend for the shared browser collections (`profiles`, `spaces`,
/// `folders`, `sharedTabs`) and extensible daemon-only collections (such as `vault` in Todo 12).
///
/// Implemented by `BrowserRegistryService` in `ferryx-remote-gateway`. All methods are
/// synchronous and called from a blocking thread (`ferryx_foundation::blocking::run_blocking`) inside
/// [`engine::sync_once`].
pub trait SharedSyncBackend: Send + Sync {
    /// Reads daemon-only sync metadata (`daemon_cursor`, `daemon_key_id`, `sync_opt_out`,
    /// `sync_account_id`, `sync_enabled`, `last_sync_at`, `unseen_collection_seq`).
    fn load_daemon_sync_meta(&self) -> Result<DaemonSyncMeta, SyncError>;

    /// Compares `key_id` against stored `daemon_key_id`. When they differ (including first sync
    /// under a key or after key rotation), resets `daemon_cursor` to `0`, clears `sync_mirror`
    /// and `sync_unseen_collections`, and stores `daemon_key_id = Some(key_id)`.
    /// Returns `true` if a reset occurred.
    fn sync_key_id_or_reset(&self, key_id: &str) -> Result<bool, SyncError>;

    /// Reads one `(version, hash)` entry from `sync_mirror`.
    fn get_mirror(
        &self,
        collection: &str,
        record_id: &str,
    ) -> Result<Option<(i64, String)>, SyncError>;

    /// Upserts one entry into `sync_mirror`.
    fn set_mirror(
        &self,
        collection: &str,
        record_id: &str,
        version: i64,
        hash: &str,
        updated_at: i64,
    ) -> Result<(), SyncError>;

    /// Atomically persists pulled daemon-collection mirror entries, advances `daemon_cursor`,
    /// records `first_unseen_seq` for unknown collections (keeping the minimum seq if already
    /// recorded), and clears entries for `replayed_collections` that are now known.
    /// Called ONLY AFTER `merge_remote_batch` / `reconcile_stale_offline_pull` succeeds.
    fn commit_daemon_pull(
        &self,
        mirrors: &[DaemonSyncMirrorEntry],
        new_cursor: i64,
        newly_unseen: &BTreeMap<String, i64>,
        replayed_collections: &[String],
    ) -> Result<(), SyncError>;

    /// Updates `last_sync_at` in daemon sync metadata after a full cycle succeeds.
    fn record_daemon_sync_time(&self, synced_at_ms: i64) -> Result<(), SyncError>;

    /// Reads the raw CRDT [`SharedBrowserState`] from `registry.sqlite`.
    fn read_shared_state(&self) -> Result<SharedBrowserState, SyncError>;

    /// Merges a batch of pulled shared records into `registry.sqlite` and emits
    /// `browserRegistryChanged` if local state changed. Returns `true` if mutated.
    fn merge_remote_batch(&self, batch: &SharedSyncBatch, now_ms: i64) -> Result<bool, SyncError>;

    /// Reconciles local shared state after a >180-day offline full pull without resurrecting
    /// expired tombstones. Returns `(mutated, outbound_batch_to_push)`.
    fn reconcile_stale_offline_pull(
        &self,
        remote: &SharedBrowserState,
        last_sync_at: i64,
        now_ms: i64,
    ) -> Result<(bool, SharedSyncBatch), SyncError>;

    /// Prunes expired shared tombstones (>180 days old) from `registry.sqlite`.
    fn prune_expired_tombstones(&self, now_ms: i64) -> Result<usize, SyncError>;

    /// Additional daemon-only collection names known by this build (extensible hook for Todo 12
    /// `vault` collection and replay tests).
    fn extra_known_collections(&self) -> Vec<String> {
        Vec::new()
    }

    /// Optional hook to handle a decrypted record belonging to an extra known collection.
    fn apply_extra_record(
        &self,
        _collection: &str,
        _id: &str,
        _version: i64,
        _plaintext: &[u8],
    ) -> Result<bool, SyncError> {
        Ok(false)
    }

    /// Batch hook called during `apply()` for all pulled records belonging to
    /// [`Self::extra_known_collections`].
    ///
    /// Defaults to invoking [`Self::apply_extra_record`] for each record in order.
    fn apply_extra_batch(
        &self,
        records: &[(String, String, i64, Vec<u8>)],
        _key: &crypto::SyncKey,
        _server: &dyn SyncServer,
    ) -> Result<bool, SyncError> {
        let mut changed = false;
        for (collection, id, version, plaintext) in records {
            changed |= self.apply_extra_record(collection, id, *version, plaintext)?;
        }
        Ok(changed)
    }

    /// Optional hook returning outbound `(collection, record_id, plaintext_bytes)` records for
    /// extra daemon-only collections (such as `"vault"`). `engine::push()` hashes each record
    /// against `sync_mirror`, seals changed records with `key`, and uploads them through the
    /// shared conflict-retrying batch writer.
    fn collect_extra_outbound(
        &self,
        _key: &crypto::SyncKey,
    ) -> Result<Vec<(String, String, Vec<u8>)>, SyncError> {
        Ok(Vec::new())
    }

    /// Clears every `sync_mirror` row for one daemon-only collection (for example when
    /// `vault.accountSync` is turned off and `DELETE /api/account/v1/sync/collections/vault` runs).
    fn clear_collection_mirror(&self, _collection: &str) -> Result<usize, SyncError> {
        Ok(0)
    }

    /// Records `first_unseen_seq` for `collection` in `sync_unseen_collections` so the next pull
    /// replays from `seq - 1` (used when re-enabling `vault.accountSync`).
    fn record_unseen_collection_for_replay(
        &self,
        _collection: &str,
        _seq: i64,
    ) -> Result<(), SyncError> {
        Ok(())
    }

    /// Optional hook notified after a full sync cycle commits (used by `vault` account mailbox
    /// telemetry to record last-sync timestamp and recompute pending item counts).
    fn on_extra_sync_committed(
        &self,
        _uploaded: usize,
        _pulled: usize,
        _synced_at_ms: i64,
    ) -> Result<(), SyncError> {
        Ok(())
    }

    /// Pre-rotation / pre-seal revocation fence: pulls and applies peer device introductions
    /// (including revocations) under `key`, failing closed on server or vault errors so unpulled
    /// revocations are never lost before a key rotation or seal.
    fn pull_and_apply_revocations(
        &self,
        _server: &dyn SyncServer,
        _key: &crypto::SyncKey,
    ) -> Result<(), SyncError> {
        Ok(())
    }

    /// Seals `key` strictly to currently active, unrevoked vault devices after pulling and
    /// applying all known revocations from `server` (even when `vault.accountSync` is disabled)
    /// and honoring any local pending removals. Returns `Ok(None)` when no vault is initialized
    /// on this host so callers may fall back to [`KeyBroker::seal`]; returns `Err(_)` fail-closed
    /// if the revocation fence itself fails.
    fn seal_sync_key_fenced(
        &self,
        _account_id: &str,
        _key: &crypto::SyncKey,
        _server: &dyn SyncServer,
    ) -> Result<Option<Vec<ferryx_vault::browser_sync_keys::SealedSyncKey>>, SyncError> {
        Ok(None)
    }

    /// Uploads this device's signed vault device introduction (carrying all known revocations)
    /// under `key` BEFORE any sealed `keys/{peer}` copy is published under `key`.
    fn upload_device_intro(
        &self,
        _server: &dyn SyncServer,
        _key: &crypto::SyncKey,
    ) -> Result<(), SyncError> {
        Ok(())
    }
}

/// Every dependency one sync operation needs. Tests build it from in-process fakes and a real
/// in-process account server.
#[derive(Clone)]
pub struct SyncContext {
    pub data_dir: PathBuf,
    pub library: Arc<BrowserLibrary>,
    pub server: Arc<dyn SyncServer>,
    pub broker: Arc<dyn KeyBroker>,
    pub key_slot: Arc<dyn KeySlot>,
    /// Daemon-only shared browser registry & sync cursor/mirror store (`registry.sqlite`).
    /// `None` only in the legacy desktop-app fallback when talking to a daemon without `browserSyncV1`.
    pub shared: Option<Arc<dyn SharedSyncBackend>>,
}

impl SyncContext {
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        state::SyncState::default_path(&self.data_dir)
    }

    /// # Errors
    /// [`SyncError::Local`] when the state database cannot be opened.
    pub fn state(&self) -> Result<state::SyncState, SyncError> {
        state::SyncState::open(&self.state_path())
    }
}
