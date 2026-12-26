//! Browser sync storage: an end-to-end encrypted blob store per account.
//!
//! The service never sees a sync key or a plaintext record. It stores one opaque ciphertext per
//! `(account, collection, record id)` with a version the client chose, orders every write in a
//! per-account sequence (the change feed), keeps a list of syncing devices, and enforces quotas.
//! Clients bind each ciphertext to its collection, id and version as associated data, so the
//! server cannot move a blob to another record or replay an old one under a newer version.
//!
//! Concurrency is optimistic: a write names the version it replaces (`expectedVersion`, 0 for a
//! new record) and the whole batch is refused with `409 SYNC_CONFLICT` when any record moved on.
//! The client then pulls, merges and retries. A write must also name the account's current key
//! id (`X-Ferryx-Sync-Key-Id`), so a device still holding a replaced key cannot write blobs no
//! other device can read.
//!
//! See `docs/browser/SYNC.md` for the design and deployment notes.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use super::service::{
    authenticate_account_reader, authenticate_user, parse_json, run_account_blocking, AccountState,
    ApiError,
};
use super::store::{now_secs, store_sqlite};

/// Collections a client may write. `keys` holds per-device sealed copies of the sync key
/// (encrypted to that device's vault identity, never to the sync key itself).
pub const SYNC_COLLECTIONS: &[&str] = &[
    "bookmarks",
    "history",
    "tabs",
    "settings",
    "keys",
    "profiles",
    "spaces",
    "folders",
    "sharedTabs",
    "vault",
];
/// Collection storing end-to-end encrypted vault items under an independent quota.
pub const VAULT_COLLECTION: &str = "vault";
/// Server capabilities reported in [`SyncMeta::features`] so clients detect older servers.
pub const SYNC_FEATURES: &[&str] = &["longPoll", "sharedTabs", "vault"];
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
/// Longest `waitMs` accepted on `GET /api/account/v1/sync/changes` (below 30 s proxy idle limits).
pub const MAX_LONG_POLL_MS: u64 = 25_000;
/// How often a parked `GET /changes` re-reads a read-only standby replica.
pub const STANDBY_RECHECK: Duration = Duration::from_secs(5);
/// Maximum concurrent parked long-poll requests per account (`429` beyond).
pub const MAX_SYNC_PARKED_WAITERS_PER_USER: usize = 40;
/// Default per-account storage quota; override with `FERRYX_SYNC_QUOTA_BYTES`.
pub const DEFAULT_QUOTA_BYTES: u64 = 64 * 1024 * 1024;
/// Default per-account `vault` collection storage quota; override with `FERRYX_VAULT_SYNC_QUOTA_BYTES`.
pub const DEFAULT_VAULT_QUOTA_BYTES: u64 = 32 * 1024 * 1024;
/// Default per-account record quota; override with `FERRYX_SYNC_QUOTA_RECORDS`.
pub const DEFAULT_QUOTA_RECORDS: u64 = 100_000;
/// Most syncing devices per account.
pub const MAX_DEVICES: usize = 20;

const MAX_ID_LEN: usize = 128;
const MAX_KEY_ID_LEN: usize = 64;
const MAX_DEVICE_NAME_LEN: usize = 80;

fn quota_bytes() -> u64 {
    std::env::var("FERRYX_SYNC_QUOTA_BYTES")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_QUOTA_BYTES)
}

fn vault_quota_bytes() -> u64 {
    std::env::var("FERRYX_VAULT_SYNC_QUOTA_BYTES")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_VAULT_QUOTA_BYTES)
}

fn quota_records() -> u64 {
    std::env::var("FERRYX_SYNC_QUOTA_RECORDS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_QUOTA_RECORDS)
}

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
    #[serde(default)]
    pub features: Vec<String>,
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
#[serde(rename_all = "camelCase")]
pub struct ChangesQuery {
    #[serde(default)]
    pub since: i64,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDeleteCollectionResult {
    pub deleted: u64,
    pub cursor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConflict {
    pub collection: String,
    pub id: String,
    pub current_version: i64,
}

fn bad_request(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

fn sql_error(context: &str) -> impl Fn(rusqlite::Error) -> ApiError + '_ {
    move |error| ApiError::internal(format!("{context}: {error}"))
}

fn valid_token(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn tables_ready(conn: &Connection) -> Result<bool, ApiError> {
    // A standby replica restored before v5 deliberately does not migrate on open.
    Ok(store_sqlite::codec::table_exists(conn, "sync_records")?)
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "SYNC_UNAVAILABLE",
        "this account store has no browser sync tables yet",
    )
}

fn account_row(
    conn: &Connection,
    user_id: &str,
) -> Result<(Option<String>, i64, u64, u64), ApiError> {
    Ok(conn
        .query_row(
            "SELECT key_id, seq, used_bytes, record_count FROM sync_accounts WHERE user_id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_error("Failed to read sync account"))?
        .unwrap_or((None, 0, 0, 0)))
}

fn ensure_account_row(tx: &Transaction<'_>, user_id: &str) -> Result<(), ApiError> {
    tx.execute(
        "INSERT INTO sync_accounts (user_id) VALUES (?1) ON CONFLICT(user_id) DO NOTHING",
        [user_id],
    )
    .map_err(sql_error("Failed to create sync account"))?;
    Ok(())
}

fn devices(conn: &Connection, user_id: &str) -> Result<Vec<SyncDeviceView>, ApiError> {
    let mut statement = conn
        .prepare(
            "SELECT device_id, name, created_at, last_seen_at FROM sync_devices
             WHERE user_id = ?1 ORDER BY created_at, device_id",
        )
        .map_err(sql_error("Failed to list sync devices"))?;
    let rows = statement
        .query_map([user_id], |row| {
            Ok(SyncDeviceView {
                device_id: row.get(0)?,
                name: row.get(1)?,
                created_at: row.get(2)?,
                last_seen_at: row.get(3)?,
            })
        })
        .map_err(sql_error("Failed to list sync devices"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(sql_error("Failed to list sync devices"))
}

/// The account's sync metadata. Works on a read-only replica.
pub fn read_meta(conn: &Connection, user_id: &str) -> Result<SyncMeta, ApiError> {
    if !tables_ready(conn)? {
        return Err(unavailable());
    }
    let (key_id, cursor, used_bytes, record_count) = account_row(conn, user_id)?;
    Ok(SyncMeta {
        account_id: user_id.to_string(),
        key_id,
        cursor,
        used_bytes,
        record_count,
        quota_bytes: quota_bytes(),
        quota_records: quota_records(),
        devices: devices(conn, user_id)?,
        features: SYNC_FEATURES
            .iter()
            .map(|feature| (*feature).to_string())
            .collect(),
    })
}

fn vault_usage(conn: &Connection, user_id: &str) -> Result<(u64, u64), ApiError> {
    let (bytes, count): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(SUM(length(ciphertext)), 0), COUNT(*) FROM sync_records
             WHERE user_id = ?1 AND collection = ?2",
            params![user_id, VAULT_COLLECTION],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sql_error("Failed to read vault sync usage"))?;
    Ok((
        u64::try_from(bytes).unwrap_or(0),
        u64::try_from(count).unwrap_or(0),
    ))
}

fn wipe(tx: &Transaction<'_>, user_id: &str) -> Result<(), ApiError> {
    tx.execute("DELETE FROM sync_records WHERE user_id = ?1", [user_id])
        .map_err(sql_error("Failed to delete sync records"))?;
    tx.execute(
        "UPDATE sync_accounts SET used_bytes = 0, record_count = 0 WHERE user_id = ?1",
        [user_id],
    )
    .map_err(sql_error("Failed to reset sync usage"))?;
    Ok(())
}

/// Compare-and-set of the account's key id. Replacing an existing key deletes every record:
/// they were encrypted to the old key and no device holding the new one can read them.
pub fn put_key(
    tx: &Transaction<'_>,
    user_id: &str,
    request: &PutSyncKey,
) -> Result<SyncMeta, ApiError> {
    if !valid_token(&request.key_id, MAX_KEY_ID_LEN) {
        return Err(bad_request(
            "INVALID_SYNC_KEY_ID",
            "keyId must be a short token",
        ));
    }
    ensure_account_row(tx, user_id)?;
    let (current, ..) = account_row(tx, user_id)?;
    if current != request.expected_key_id {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_KEY_CONFLICT",
            "another device set a different sync key",
        )
        .with_details(serde_json::json!({ "currentKeyId": current })));
    }
    if current.as_deref() != Some(request.key_id.as_str()) {
        if current.is_some() {
            wipe(tx, user_id)?;
        }
        tx.execute(
            "UPDATE sync_accounts SET key_id = ?2 WHERE user_id = ?1",
            params![user_id, request.key_id],
        )
        .map_err(sql_error("Failed to set sync key id"))?;
    }
    read_meta(tx, user_id)
}

/// Turns sync off for the whole account: key id, records and devices are removed.
pub fn delete_all(tx: &Transaction<'_>, user_id: &str) -> Result<(), ApiError> {
    wipe(tx, user_id)?;
    tx.execute("DELETE FROM sync_devices WHERE user_id = ?1", [user_id])
        .map_err(sql_error("Failed to delete sync devices"))?;
    tx.execute(
        "UPDATE sync_accounts SET key_id = NULL WHERE user_id = ?1",
        [user_id],
    )
    .map_err(sql_error("Failed to clear sync key"))?;
    Ok(())
}

/// Deletes every record in `collection` for `user_id`. Refuses unknown collections, `keys`
/// (sync keys are replaced by `PUT /api/account/v1/sync/key` or removed with the whole sync
/// store), and callers whose `X-Ferryx-Sync-Key-Id` does not match the account's current key.
pub fn delete_collection(
    tx: &Transaction<'_>,
    user_id: &str,
    key_id: Option<&str>,
    collection: &str,
) -> Result<SyncDeleteCollectionResult, ApiError> {
    if !tables_ready(tx)? {
        return Err(unavailable());
    }
    if collection == "keys" {
        return Err(bad_request(
            "INVALID_SYNC_COLLECTION",
            "collection keys cannot be deleted directly",
        ));
    }
    if !SYNC_COLLECTIONS.contains(&collection) {
        return Err(bad_request(
            "INVALID_SYNC_COLLECTION",
            format!("unknown collection {collection}"),
        ));
    }
    ensure_account_row(tx, user_id)?;
    let (current_key, seq, ..) = account_row(tx, user_id)?;
    let Some(current_key) = current_key else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_KEY_UNSET",
            "set a sync key first",
        ));
    };
    if key_id != Some(current_key.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_KEY_MISMATCH",
            "the sync key changed; set this device up again",
        )
        .with_details(serde_json::json!({ "currentKeyId": current_key })));
    }
    let (removed_bytes, removed_count): (i64, i64) = tx
        .query_row(
            "SELECT COALESCE(SUM(length(ciphertext)), 0), COUNT(*) FROM sync_records
             WHERE user_id = ?1 AND collection = ?2",
            params![user_id, collection],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sql_error("Failed to measure sync collection"))?;
    let deleted = tx
        .execute(
            "DELETE FROM sync_records WHERE user_id = ?1 AND collection = ?2",
            params![user_id, collection],
        )
        .map_err(sql_error("Failed to delete sync collection"))?;
    if deleted > 0 && collection != VAULT_COLLECTION {
        tx.execute(
            "UPDATE sync_accounts SET used_bytes = MAX(0, used_bytes - ?2),
                 record_count = MAX(0, record_count - ?3) WHERE user_id = ?1",
            params![user_id, removed_bytes.max(0), removed_count.max(0)],
        )
        .map_err(sql_error("Failed to update sync usage"))?;
    }
    Ok(SyncDeleteCollectionResult {
        deleted: u64::try_from(deleted).unwrap_or(u64::MAX),
        cursor: seq,
    })
}

/// Registers a device or refreshes its name and last-seen time.
pub fn put_device(
    tx: &Transaction<'_>,
    user_id: &str,
    device_id: &str,
    request: &PutSyncDevice,
    now: u64,
) -> Result<SyncDeviceView, ApiError> {
    if !valid_token(device_id, MAX_ID_LEN) {
        return Err(bad_request(
            "INVALID_SYNC_DEVICE",
            "device id must be a short token",
        ));
    }
    let name: String = request
        .name
        .trim()
        .chars()
        .take(MAX_DEVICE_NAME_LEN)
        .collect();
    if name.is_empty() {
        return Err(bad_request("INVALID_SYNC_DEVICE", "device name is empty"));
    }
    let known = devices(tx, user_id)?;
    let existing = known.iter().find(|device| device.device_id == device_id);
    if existing.is_none() && known.len() >= MAX_DEVICES {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_DEVICE_LIMIT",
            format!("an account can sync at most {MAX_DEVICES} devices"),
        ));
    }
    let created_at = existing.map_or(now, |device| device.created_at);
    tx.execute(
        "INSERT INTO sync_devices (user_id, device_id, name, created_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(user_id, device_id) DO UPDATE SET name = excluded.name,
             last_seen_at = excluded.last_seen_at",
        params![user_id, device_id, name, created_at, now],
    )
    .map_err(sql_error("Failed to register sync device"))?;
    Ok(SyncDeviceView {
        device_id: device_id.to_string(),
        name,
        created_at,
        last_seen_at: now,
    })
}

/// Forgets a device and its sealed key copy. Its tabs record stays until a device rewrites it;
/// clients show tabs only for devices still listed.
pub fn delete_device(
    tx: &Transaction<'_>,
    user_id: &str,
    device_id: &str,
) -> Result<bool, ApiError> {
    let removed = tx
        .execute(
            "DELETE FROM sync_devices WHERE user_id = ?1 AND device_id = ?2",
            params![user_id, device_id],
        )
        .map_err(sql_error("Failed to delete sync device"))?;
    let sealed: Option<i64> = tx
        .query_row(
            "SELECT length(ciphertext) FROM sync_records
             WHERE user_id = ?1 AND collection = 'keys' AND record_id = ?2",
            params![user_id, device_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error("Failed to read sealed key"))?;
    if let Some(bytes) = sealed {
        tx.execute(
            "DELETE FROM sync_records WHERE user_id = ?1 AND collection = 'keys' AND record_id = ?2",
            params![user_id, device_id],
        )
        .map_err(sql_error("Failed to delete sealed key"))?;
        tx.execute(
            "UPDATE sync_accounts SET used_bytes = MAX(0, used_bytes - ?2),
                 record_count = MAX(0, record_count - 1) WHERE user_id = ?1",
            params![user_id, bytes],
        )
        .map_err(sql_error("Failed to update sync usage"))?;
    }
    Ok(removed > 0)
}

/// Applies a write batch atomically. Nothing is written when any record conflicts or a quota
/// would be exceeded.
pub fn write_batch(
    tx: &Transaction<'_>,
    user_id: &str,
    key_id: Option<&str>,
    batch: &SyncWriteBatch,
    now: u64,
) -> Result<SyncWriteResult, ApiError> {
    if batch.records.len() > MAX_BATCH_RECORDS {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SYNC_BATCH_TOO_LARGE",
            format!("a batch holds at most {MAX_BATCH_RECORDS} records"),
        ));
    }
    ensure_account_row(tx, user_id)?;
    let (current_key, mut seq, used_bytes, record_count) = account_row(tx, user_id)?;
    let Some(current_key) = current_key else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_KEY_UNSET",
            "set a sync key first",
        ));
    };
    if key_id != Some(current_key.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_KEY_MISMATCH",
            "the sync key changed; set this device up again",
        )
        .with_details(serde_json::json!({ "currentKeyId": current_key })));
    }

    let mut decoded = Vec::with_capacity(batch.records.len());
    let mut seen = std::collections::BTreeSet::new();
    for record in &batch.records {
        if !SYNC_COLLECTIONS.contains(&record.collection.as_str()) {
            return Err(bad_request(
                "INVALID_SYNC_COLLECTION",
                format!("unknown collection {}", record.collection),
            ));
        }
        if !valid_token(&record.id, MAX_ID_LEN) {
            return Err(bad_request(
                "INVALID_SYNC_RECORD",
                "record id must be a short token",
            ));
        }
        if !seen.insert((record.collection.as_str(), record.id.as_str())) {
            return Err(bad_request(
                "INVALID_SYNC_RECORD",
                "a batch names each record once",
            ));
        }
        if record.expected_version < 0 {
            return Err(bad_request(
                "INVALID_SYNC_RECORD",
                "expectedVersion must be nonnegative",
            ));
        }
        let bytes = BASE64
            .decode(record.ciphertext.as_bytes())
            .map_err(|_| bad_request("INVALID_SYNC_RECORD", "ciphertext must be base64"))?;
        if bytes.is_empty() || bytes.len() > MAX_RECORD_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "SYNC_RECORD_TOO_LARGE",
                format!("a record is at most {MAX_RECORD_BYTES} bytes"),
            ));
        }
        decoded.push((record, bytes));
    }

    let mut conflicts = Vec::new();
    let mut browser_bytes_delta: i64 = 0;
    let mut browser_records_delta: i64 = 0;
    let mut vault_bytes_delta: i64 = 0;
    let mut vault_records_delta: i64 = 0;
    let mut previous = Vec::with_capacity(decoded.len());
    for (record, bytes) in &decoded {
        let current: Option<(i64, i64)> = tx
            .query_row(
                "SELECT version, length(ciphertext) FROM sync_records
                 WHERE user_id = ?1 AND collection = ?2 AND record_id = ?3",
                params![user_id, record.collection, record.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_error("Failed to read sync record"))?;
        let current_version = current.map_or(0, |(version, _)| version);
        if current_version != record.expected_version {
            conflicts.push(SyncConflict {
                collection: record.collection.clone(),
                id: record.id.clone(),
                current_version,
            });
            continue;
        }
        let new_len = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
        let (bytes_delta, records_delta) = if record.collection == VAULT_COLLECTION {
            (&mut vault_bytes_delta, &mut vault_records_delta)
        } else {
            (&mut browser_bytes_delta, &mut browser_records_delta)
        };
        match current {
            Some((_, old_len)) => *bytes_delta += new_len - old_len,
            None => {
                *bytes_delta += new_len;
                *records_delta += 1;
            }
        }
        previous.push(current_version);
    }
    if !conflicts.is_empty() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SYNC_CONFLICT",
            "records changed on the server; pull and merge first",
        )
        .with_details(serde_json::json!({ "conflicts": conflicts })));
    }
    let next_bytes = i64::try_from(used_bytes)
        .unwrap_or(i64::MAX)
        .saturating_add(browser_bytes_delta)
        .max(0);
    let next_records = i64::try_from(record_count)
        .unwrap_or(i64::MAX)
        .saturating_add(browser_records_delta)
        .max(0);
    let (quota_bytes, quota_records) = (quota_bytes(), quota_records());
    if (browser_bytes_delta > 0 && u64::try_from(next_bytes).unwrap_or(u64::MAX) > quota_bytes)
        || (browser_records_delta > 0
            && u64::try_from(next_records).unwrap_or(u64::MAX) > quota_records)
    {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SYNC_QUOTA_EXCEEDED",
            "this account's sync storage is full",
        )
        .with_details(serde_json::json!({
            "usedBytes": used_bytes,
            "quotaBytes": quota_bytes,
            "recordCount": record_count,
            "quotaRecords": quota_records,
        })));
    }
    if vault_bytes_delta > 0 || vault_records_delta > 0 {
        let (vault_used_bytes, vault_record_count) = vault_usage(tx, user_id)?;
        let next_vault_bytes = i64::try_from(vault_used_bytes)
            .unwrap_or(i64::MAX)
            .saturating_add(vault_bytes_delta)
            .max(0);
        let next_vault_records = i64::try_from(vault_record_count)
            .unwrap_or(i64::MAX)
            .saturating_add(vault_records_delta)
            .max(0);
        let vault_quota = vault_quota_bytes();
        if (vault_bytes_delta > 0
            && u64::try_from(next_vault_bytes).unwrap_or(u64::MAX) > vault_quota)
            || (vault_records_delta > 0
                && u64::try_from(next_vault_records).unwrap_or(u64::MAX) > quota_records)
        {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "SYNC_QUOTA_EXCEEDED",
                "this account's vault sync storage is full",
            )
            .with_details(serde_json::json!({
                "collection": VAULT_COLLECTION,
                "usedBytes": vault_used_bytes,
                "quotaBytes": vault_quota,
                "recordCount": vault_record_count,
                "quotaRecords": quota_records,
            })));
        }
    }

    let mut written = Vec::with_capacity(decoded.len());
    for ((record, bytes), current_version) in decoded.iter().zip(previous) {
        seq += 1;
        let version = current_version + 1;
        tx.execute(
            "INSERT INTO sync_records (user_id, collection, record_id, version, seq, ciphertext, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(user_id, collection, record_id) DO UPDATE SET version = excluded.version,
                 seq = excluded.seq, ciphertext = excluded.ciphertext, updated_at = excluded.updated_at",
            params![user_id, record.collection, record.id, version, seq, bytes, now],
        )
        .map_err(sql_error("Failed to write sync record"))?;
        written.push(SyncWritten {
            collection: record.collection.clone(),
            id: record.id.clone(),
            version,
            seq,
        });
    }
    tx.execute(
        "UPDATE sync_accounts SET seq = ?2, used_bytes = ?3, record_count = ?4 WHERE user_id = ?1",
        params![user_id, seq, next_bytes, next_records],
    )
    .map_err(sql_error("Failed to update sync account"))?;
    Ok(SyncWriteResult {
        cursor: seq,
        written,
    })
}

/// One page of the change feed after `since`, oldest first. Each record appears once, at its
/// latest version: a record rewritten twice after `since` is sent once.
pub fn changes(
    conn: &Connection,
    user_id: &str,
    since: i64,
    limit: usize,
) -> Result<SyncChanges, ApiError> {
    if !tables_ready(conn)? {
        return Err(unavailable());
    }
    let limit = limit.clamp(1, MAX_FEED_PAGE);
    let mut statement = conn
        .prepare(
            "SELECT collection, record_id, version, seq, ciphertext FROM sync_records
             WHERE user_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )
        .map_err(sql_error("Failed to read sync changes"))?;
    let rows = statement
        .query_map(
            params![user_id, since, i64::try_from(limit + 1).unwrap_or(i64::MAX)],
            |row| {
                let bytes: Vec<u8> = row.get(4)?;
                Ok(SyncChange {
                    collection: row.get(0)?,
                    id: row.get(1)?,
                    version: row.get(2)?,
                    seq: row.get(3)?,
                    ciphertext: BASE64.encode(bytes),
                })
            },
        )
        .map_err(sql_error("Failed to read sync changes"))?;
    let mut changes = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error("Failed to read sync changes"))?;
    let more = changes.len() > limit;
    changes.truncate(limit);
    let cursor = match changes.last() {
        Some(last) => last.seq,
        None => account_row(conn, user_id)?.1.max(since),
    };
    Ok(SyncChanges {
        changes,
        cursor,
        more,
    })
}

/// One record at its current version, or `None`. A new device reads its sealed key this way.
pub fn read_record(
    conn: &Connection,
    user_id: &str,
    collection: &str,
    id: &str,
) -> Result<Option<SyncChange>, ApiError> {
    if !tables_ready(conn)? {
        return Err(unavailable());
    }
    conn.query_row(
        "SELECT collection, record_id, version, seq, ciphertext FROM sync_records
         WHERE user_id = ?1 AND collection = ?2 AND record_id = ?3",
        params![user_id, collection, id],
        |row| {
            let bytes: Vec<u8> = row.get(4)?;
            Ok(SyncChange {
                collection: row.get(0)?,
                id: row.get(1)?,
                version: row.get(2)?,
                seq: row.get(3)?,
                ciphertext: BASE64.encode(bytes),
            })
        },
    )
    .optional()
    .map_err(sql_error("Failed to read sync record"))
}

fn header_key_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get(SYNC_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// A parked `GET /changes?waitMs=...` waiter slot and optional watch subscription. Dropping it,
/// including when a client disconnects and axum drops the handler future, releases the slot and
/// removes the account's watch entry once no waiter remains.
struct SyncPark {
    state: Arc<AccountState>,
    user_id: String,
    receiver: Option<watch::Receiver<u64>>,
    #[cfg(test)]
    sleeping_recorded: bool,
}

impl SyncPark {
    fn acquire(state: &Arc<AccountState>, user_id: &str, subscribe: bool) -> Option<Self> {
        let receiver = state.try_park_browser_sync(user_id, subscribe)?;
        Some(Self {
            state: Arc::clone(state),
            user_id: user_id.to_string(),
            receiver,
            #[cfg(test)]
            sleeping_recorded: false,
        })
    }

    #[cfg(test)]
    fn note_sleeping(&mut self) {
        if !self.sleeping_recorded {
            self.sleeping_recorded = true;
            self.state.note_browser_sync_sleeping(&self.user_id);
        }
    }
}

impl Drop for SyncPark {
    fn drop(&mut self) {
        drop(self.receiver.take());
        #[cfg(test)]
        if self.sleeping_recorded {
            self.state.unnote_browser_sync_sleeping(&self.user_id);
        }
        self.state.release_browser_sync_park(&self.user_id);
    }
}

async fn read_changes(
    state: &Arc<AccountState>,
    user_id: &str,
    since: i64,
    limit: usize,
) -> Result<SyncChanges, ApiError> {
    let dir = state.data_dir.clone();
    let user_id = user_id.to_string();
    run_account_blocking(move || {
        store_sqlite::lease_read(&dir, |conn| changes(conn, &user_id, since, limit))
    })
    .await
}

pub async fn get_meta(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<Json<SyncMeta>, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_read(&state.data_dir, |conn| read_meta(conn, &user.user_id))
    })
    .await
    .map(Json)
}

pub async fn put_key_route(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<SyncMeta>, ApiError> {
    let request: PutSyncKey = parse_json(body).await?;
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        let meta = store_sqlite::lease_transaction(&state.data_dir, |tx| {
            put_key(tx, &user.user_id, &request)
        })?;
        state.notify_browser_sync(&user.user_id);
        Ok(meta)
    })
    .await
    .map(Json)
}

pub async fn delete_all_route(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_transaction(&state.data_dir, |tx| delete_all(tx, &user.user_id))?;
        state.notify_browser_sync(&user.user_id);
        Ok(())
    })
    .await
    .map(|()| StatusCode::NO_CONTENT)
}

pub async fn delete_collection_route(
    State(state): State<Arc<AccountState>>,
    AxumPath(collection): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<SyncDeleteCollectionResult>, ApiError> {
    let key_id = header_key_id(&headers);
    let path = format!("/api/account/v1/sync/collections/{collection}");
    run_account_blocking(move || {
        let user = authenticate_account_reader(&state, &headers, "DELETE", &path)?;
        let result = store_sqlite::lease_transaction(&state.data_dir, |tx| {
            delete_collection(tx, &user.user_id, key_id.as_deref(), &collection)
        })?;
        state.notify_browser_sync(&user.user_id);
        Ok(result)
    })
    .await
    .map(Json)
}

pub async fn put_device_route(
    State(state): State<Arc<AccountState>>,
    AxumPath(device_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<SyncDeviceView>, ApiError> {
    let request: PutSyncDevice = parse_json(body).await?;
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_transaction(&state.data_dir, |tx| {
            put_device(tx, &user.user_id, &device_id, &request, now_secs())
        })
    })
    .await
    .map(Json)
}

pub async fn delete_device_route(
    State(state): State<Arc<AccountState>>,
    AxumPath(device_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_transaction(&state.data_dir, |tx| {
            delete_device(tx, &user.user_id, &device_id)
        })
    })
    .await
    .map(|removed| {
        if removed {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        }
    })
}

pub async fn get_changes(
    State(state): State<Arc<AccountState>>,
    Query(query): Query<ChangesQuery>,
    headers: HeaderMap,
) -> Result<Json<SyncChanges>, ApiError> {
    let since = query.since.max(0);
    let limit = query.limit.unwrap_or(MAX_FEED_PAGE);
    let wait_ms = query.wait_ms.unwrap_or(0).min(MAX_LONG_POLL_MS);
    let auth_state = Arc::clone(&state);
    let (user, read_only) = run_account_blocking(move || {
        let user = authenticate_user(&auth_state, &headers)?;
        Ok((user, auth_state.is_read_only()))
    })
    .await?;
    if wait_ms == 0 {
        return read_changes(&state, &user.user_id, since, limit)
            .await
            .map(Json);
    }
    // Reserve the waiter slot and subscribe before the first read so a write committing after
    // that read still wakes this park.
    let mut park = SyncPark::acquire(&state, &user.user_id, !read_only).ok_or_else(|| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "SYNC_TOO_MANY_WAITERS",
            format!(
                "at most {MAX_SYNC_PARKED_WAITERS_PER_USER} concurrent sync long-poll requests per account"
            ),
        )
        .with_details(serde_json::json!({ "limit": MAX_SYNC_PARKED_WAITERS_PER_USER }))
    })?;
    let page = read_changes(&state, &user.user_id, since, limit).await?;
    if !page.changes.is_empty() {
        return Ok(Json(page));
    }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    #[cfg(test)]
    park.note_sleeping();
    loop {
        if let Some(receiver) = park.receiver.as_mut() {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    return read_changes(&state, &user.user_id, since, limit).await.map(Json);
                }
                result = receiver.changed() => {
                    let page = read_changes(&state, &user.user_id, since, limit).await?;
                    if !page.changes.is_empty() || result.is_err() || Instant::now() >= deadline {
                        return Ok(Json(page));
                    }
                }
            }
        } else {
            // A read-only standby receives writes only through replication, which notifies
            // nothing in this process, so re-read the replica every 5 s until the deadline.
            let tick = (Instant::now() + STANDBY_RECHECK).min(deadline);
            tokio::time::sleep_until(tick).await;
            let page = read_changes(&state, &user.user_id, since, limit).await?;
            if !page.changes.is_empty() || tick >= deadline {
                return Ok(Json(page));
            }
        }
    }
}

pub async fn get_record(
    State(state): State<Arc<AccountState>>,
    AxumPath((collection, id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<SyncChange>, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_read(&state.data_dir, |conn| {
            read_record(conn, &user.user_id, &collection, &id)
        })?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "SYNC_RECORD_NOT_FOUND",
                "no such sync record",
            )
        })
    })
    .await
    .map(Json)
}

pub async fn post_records(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<SyncWriteResult>, ApiError> {
    let batch: SyncWriteBatch = parse_json(body).await?;
    let key_id = header_key_id(&headers);
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        let result = store_sqlite::lease_transaction(&state.data_dir, |tx| {
            write_batch(tx, &user.user_id, key_id.as_deref(), &batch, now_secs())
        })?;
        if !result.written.is_empty() {
            state.notify_browser_sync(&user.user_id);
        }
        Ok(result)
    })
    .await
    .map(Json)
}

/// The sync routes, merged into the account router with their own body limit.
pub fn routes() -> axum::Router<Arc<AccountState>> {
    use axum::extract::DefaultBodyLimit;
    use axum::routing::{delete, get, post, put};
    axum::Router::new()
        .route("/api/account/v1/sync", delete(delete_all_route))
        .route(
            "/api/account/v1/sync/collections/{name}",
            delete(delete_collection_route),
        )
        .route("/api/account/v1/sync/meta", get(get_meta))
        .route("/api/account/v1/sync/key", put(put_key_route))
        .route(
            "/api/account/v1/sync/devices/{device_id}",
            put(put_device_route).delete(delete_device_route),
        )
        .route("/api/account/v1/sync/changes", get(get_changes))
        .route(
            "/api/account/v1/sync/records/{collection}/{id}",
            get(get_record),
        )
        .route(
            "/api/account/v1/sync/records",
            post(post_records).layer(DefaultBodyLimit::max(MAX_SYNC_BODY_BYTES)),
        )
}

#[cfg(test)]
#[path = "browser_sync_tests.rs"]
mod tests;
