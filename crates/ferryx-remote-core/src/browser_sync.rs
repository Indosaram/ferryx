use serde::{Deserialize, Serialize};

/// Collections a client may write. `keys` holds per-device sealed copies of the sync key
/// (encrypted to that device's vault identity, never to the sync key itself).
pub const SYNC_COLLECTIONS: &[&str] = &["bookmarks", "history", "tabs", "settings", "keys"];
/// Header naming the key id the writer encrypted with.
pub const SYNC_KEY_HEADER: &str = "x-ferryx-sync-key-id";
/// Largest single ciphertext.
pub const MAX_RECORD_BYTES: usize = 64 * 1024;
/// Most records in one write batch.
pub const MAX_BATCH_RECORDS: usize = 200;
/// Request body cap for the sync routes (a full batch of base64 blobs plus JSON framing).
pub const MAX_SYNC_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Most changes one feed page returns.
pub const MAX_FEED_PAGE: usize = 500;
/// Default per-account storage quota; override with `FERRYX_SYNC_QUOTA_BYTES`.
pub const DEFAULT_QUOTA_BYTES: u64 = 64 * 1024 * 1024;
/// Default per-account record quota; override with `FERRYX_SYNC_QUOTA_RECORDS`.
pub const DEFAULT_QUOTA_RECORDS: u64 = 100_000;
/// Most syncing devices per account.
pub const MAX_DEVICES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceView {
    pub device_id: String,
    pub name: String,
    pub created_at: u64,
    pub last_seen_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncMeta {
    pub account_id: String,
    pub key_id: Option<String>,
    /// Highest sequence number written so far; a client that has seen it is up to date.
    pub cursor: i64,
    pub used_bytes: u64,
    pub record_count: u64,
    pub quota_bytes: u64,
    pub quota_records: u64,
    pub devices: Vec<SyncDeviceView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PutSyncKey {
    /// The key id the caller believes is current (`null` when it believes none is set).
    pub expected_key_id: Option<String>,
    pub key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PutSyncDevice {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncWrite {
    pub collection: String,
    pub id: String,
    pub expected_version: i64,
    /// Standard base64 of the ciphertext.
    pub ciphertext: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncWriteBatch {
    pub records: Vec<SyncWrite>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncWritten {
    pub collection: String,
    pub id: String,
    pub version: i64,
    pub seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncWriteResult {
    pub cursor: i64,
    pub written: Vec<SyncWritten>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncChange {
    pub collection: String,
    pub id: String,
    pub version: i64,
    pub seq: i64,
    pub ciphertext: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncChanges {
    pub changes: Vec<SyncChange>,
    /// Pass back as `since` for the next page.
    pub cursor: i64,
    pub more: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChangesQuery {
    #[serde(default)]
    pub since: i64,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConflict {
    pub collection: String,
    pub id: String,
    pub current_version: i64,
}
