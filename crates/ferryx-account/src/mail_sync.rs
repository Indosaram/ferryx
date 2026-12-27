//! Mail decision sync storage: an end-to-end encrypted record store per account, kept apart
//! from browser sync so that turning browser sync off or replacing its key cannot erase it.
//!
//! The service never sees a sync key, a plaintext record or what a record is about. The pattern
//! is browser sync's: one opaque ciphertext per record with a version, a per-account sequence as
//! the change feed, and `409 MAIL_SYNC_CONFLICT` when a write names a version that moved on.
//! The key is created once: a second device that tries gets `409 MAIL_SYNC_KEY_EXISTS` and has
//! to be given the key by its owner.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::Deserialize;

pub use ferryx_mail_proto::sync::*;

use super::service::{authenticate_user, parse_json, run_account_blocking, AccountState, ApiError};
use super::store::{now_secs, store_sqlite};

const MAX_ID_LEN: usize = 64;
/// A full batch of base64 ciphertexts plus JSON framing.
const MAX_BODY_BYTES: usize = 9 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct Quota {
    pub bytes: u64,
    pub records: u64,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            bytes: MAIL_SYNC_QUOTA_BYTES,
            records: MAIL_SYNC_QUOTA_RECORDS,
        }
    }
}

fn bad_request(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, code, message)
}

fn sql_error(context: &'static str) -> impl Fn(rusqlite::Error) -> ApiError {
    move |error| ApiError::internal(format!("{context}: {error}"))
}

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn require_tables(conn: &Connection) -> Result<(), ApiError> {
    // A standby replica restored before v15 deliberately does not migrate on open.
    if store_sqlite::codec::table_exists(conn, "mail_sync_records")? {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "MAIL_SYNC_UNAVAILABLE",
        "this account store has no mail sync tables yet",
    ))
}

struct AccountRow {
    key_id: Option<String>,
    seq: i64,
}

fn account_row(conn: &Connection, user_id: &str) -> Result<AccountRow, ApiError> {
    Ok(conn
        .query_row(
            "SELECT key_id, seq FROM mail_sync_accounts WHERE user_id = ?1",
            [user_id],
            |row| {
                Ok(AccountRow {
                    key_id: row.get(0)?,
                    seq: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(sql_error("Failed to read mail sync account"))?
        .unwrap_or(AccountRow {
            key_id: None,
            seq: 0,
        }))
}

/// Bytes and records the account holds.
fn usage(conn: &Connection, user_id: &str) -> Result<(u64, u64), ApiError> {
    conn.query_row(
        "SELECT COALESCE(SUM(length(ciphertext)), 0), COUNT(*)
         FROM mail_sync_records WHERE user_id = ?1",
        [user_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .map_err(sql_error("Failed to read mail sync usage"))
}

pub fn read_meta(conn: &Connection, user_id: &str, quota: Quota) -> Result<MailSyncMeta, ApiError> {
    require_tables(conn)?;
    let row = account_row(conn, user_id)?;
    let (used_bytes, record_count) = usage(conn, user_id)?;
    Ok(MailSyncMeta {
        account_id: user_id.to_string(),
        key_id: row.key_id,
        cursor: row.seq,
        used_bytes,
        record_count,
        quota_bytes: quota.bytes,
        quota_records: quota.records,
    })
}

/// Create-once. Repeating the call with the same key id is accepted, so a lost answer is safe.
pub fn create_key(
    tx: &Transaction<'_>,
    user_id: &str,
    request: &CreateMailSyncKey,
) -> Result<MailSyncMeta, ApiError> {
    require_tables(tx)?;
    if !valid_token(&request.key_id) {
        return Err(bad_request(
            "INVALID_MAIL_SYNC_KEY_ID",
            "keyId must be a short token",
        ));
    }
    match account_row(tx, user_id)?.key_id {
        Some(current) if current != request.key_id => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "MAIL_SYNC_KEY_EXISTS",
                "another device already created the mail sync key",
            )
            .with_details(serde_json::json!({ "currentKeyId": current })));
        }
        Some(_) => {}
        None => {
            tx.execute(
                "INSERT INTO mail_sync_accounts (user_id, key_id) VALUES (?1, ?2)
                 ON CONFLICT(user_id) DO UPDATE SET key_id = excluded.key_id",
                params![user_id, request.key_id],
            )
            .map_err(sql_error("Failed to create mail sync key"))?;
        }
    }
    read_meta(tx, user_id, Quota::default())
}

/// Removes the key and every record, for an owner who lost the key. The sequence is kept, so a
/// device that still holds an old cursor misses nothing written afterwards.
pub fn delete_all(tx: &Transaction<'_>, user_id: &str) -> Result<(), ApiError> {
    require_tables(tx)?;
    tx.execute(
        "DELETE FROM mail_sync_records WHERE user_id = ?1",
        [user_id],
    )
    .map_err(sql_error("Failed to delete mail sync records"))?;
    tx.execute(
        "UPDATE mail_sync_accounts SET key_id = NULL WHERE user_id = ?1",
        [user_id],
    )
    .map_err(sql_error("Failed to clear mail sync key"))?;
    Ok(())
}

/// Applies a write batch atomically: nothing is written when any record conflicts or the quota
/// would be exceeded. Tombstones older than the retention are dropped first.
pub fn write_batch(
    tx: &Transaction<'_>,
    user_id: &str,
    key_id: Option<&str>,
    batch: &MailSyncBatch,
    now: u64,
    quota: Quota,
) -> Result<MailSyncWriteResult, ApiError> {
    require_tables(tx)?;
    if batch.records.len() > MAIL_SYNC_MAX_BATCH_RECORDS {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "MAIL_SYNC_BATCH_TOO_LARGE",
            "too many records in one batch",
        ));
    }
    let row = account_row(tx, user_id)?;
    let Some(current_key) = row.key_id else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "MAIL_SYNC_KEY_UNSET",
            "create a sync key first",
        ));
    };
    if key_id != Some(current_key.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "MAIL_SYNC_KEY_MISMATCH",
            "the sync key changed; set this device up again",
        )
        .with_details(serde_json::json!({ "currentKeyId": current_key })));
    }
    tx.execute(
        "DELETE FROM mail_sync_records WHERE user_id = ?1 AND deleted = 1 AND updated_at <= ?2",
        params![user_id, now.saturating_sub(MAIL_SYNC_TOMBSTONE_SECS)],
    )
    .map_err(sql_error("Failed to drop old mail sync tombstones"))?;

    let (mut used_bytes, mut record_count) = usage(tx, user_id)?;
    let (was_bytes, was_count) = (used_bytes, record_count);
    let mut seen = std::collections::BTreeSet::new();
    let mut decoded = Vec::with_capacity(batch.records.len());
    let mut conflicts = Vec::new();
    for record in &batch.records {
        if !valid_token(&record.id)
            || !seen.insert(record.id.as_str())
            || record.expected_version < 0
        {
            return Err(bad_request(
                "INVALID_MAIL_SYNC_RECORD",
                "record ids are short tokens named once per batch",
            ));
        }
        let bytes = BASE64
            .decode(record.ciphertext.as_bytes())
            .map_err(|_| bad_request("INVALID_MAIL_SYNC_RECORD", "ciphertext must be base64"))?;
        if bytes.is_empty() || bytes.len() > MAIL_SYNC_MAX_RECORD_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "MAIL_SYNC_RECORD_TOO_LARGE",
                "a record is too large",
            ));
        }
        let current: Option<(i64, u64)> = tx
            .query_row(
                "SELECT version, length(ciphertext) FROM mail_sync_records
                 WHERE user_id = ?1 AND record_id = ?2",
                params![user_id, record.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_error("Failed to read mail sync record"))?;
        let current_version = current.map_or(0, |(version, _)| version);
        if current_version != record.expected_version {
            conflicts.push(serde_json::json!({
                "id": record.id,
                "currentVersion": current_version,
            }));
            continue;
        }
        match current {
            Some((_, old)) => used_bytes = used_bytes.saturating_sub(old),
            None => record_count += 1,
        }
        used_bytes = used_bytes.saturating_add(bytes.len() as u64);
        decoded.push((record, bytes, current_version + 1));
    }
    if !conflicts.is_empty() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "MAIL_SYNC_CONFLICT",
            "records changed on the server; pull and merge first",
        )
        .with_details(serde_json::json!({ "conflicts": conflicts })));
    }
    // A write that does not grow the store is accepted even above a lowered quota.
    if (used_bytes > was_bytes && used_bytes > quota.bytes)
        || (record_count > was_count && record_count > quota.records)
    {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "MAIL_SYNC_QUOTA_EXCEEDED",
            "this account's mail sync storage is full",
        )
        .with_details(serde_json::json!({
            "quotaBytes": quota.bytes,
            "quotaRecords": quota.records,
        })));
    }

    let mut seq = row.seq;
    let mut written = Vec::with_capacity(decoded.len());
    for (record, bytes, version) in decoded {
        seq += 1;
        tx.execute(
            "INSERT INTO mail_sync_records
                 (user_id, record_id, version, seq, ciphertext, deleted, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(user_id, record_id) DO UPDATE SET version = excluded.version,
                 seq = excluded.seq, ciphertext = excluded.ciphertext,
                 deleted = excluded.deleted, updated_at = excluded.updated_at",
            params![user_id, record.id, version, seq, bytes, record.deleted, now],
        )
        .map_err(sql_error("Failed to write mail sync record"))?;
        written.push(MailSyncWritten {
            id: record.id.clone(),
            version,
            seq,
        });
    }
    tx.execute(
        "UPDATE mail_sync_accounts SET seq = ?2 WHERE user_id = ?1",
        params![user_id, seq],
    )
    .map_err(sql_error("Failed to update mail sync account"))?;
    Ok(MailSyncWriteResult {
        cursor: seq,
        written,
    })
}

/// One page of the change feed after `since`, oldest first, each record at its latest version.
pub fn changes(
    conn: &Connection,
    user_id: &str,
    since: i64,
    limit: usize,
) -> Result<MailSyncChanges, ApiError> {
    require_tables(conn)?;
    let limit = limit.clamp(1, MAIL_SYNC_MAX_FEED_PAGE);
    let mut statement = conn
        .prepare(
            "SELECT record_id, version, seq, ciphertext, deleted FROM mail_sync_records
             WHERE user_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )
        .map_err(sql_error("Failed to read mail sync changes"))?;
    let rows = statement
        .query_map(params![user_id, since, limit + 1], |row| {
            let bytes: Vec<u8> = row.get(3)?;
            Ok(MailSyncChange {
                id: row.get(0)?,
                version: row.get(1)?,
                seq: row.get(2)?,
                ciphertext: BASE64.encode(bytes),
                deleted: row.get(4)?,
            })
        })
        .map_err(sql_error("Failed to read mail sync changes"))?;
    let mut changes = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error("Failed to read mail sync changes"))?;
    let more = changes.len() > limit;
    changes.truncate(limit);
    let cursor = match changes.last() {
        Some(last) => last.seq,
        None => account_row(conn, user_id)?.seq.max(since),
    };
    Ok(MailSyncChanges {
        changes,
        cursor,
        more,
    })
}

#[derive(Debug, Default, Deserialize)]
struct FeedQuery {
    #[serde(default)]
    since: i64,
    limit: Option<usize>,
}

async fn get_meta(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<Json<MailSyncMeta>, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_read(&state.data_dir, |conn| {
            read_meta(conn, &user.user_id, Quota::default())
        })
    })
    .await
    .map(Json)
}

async fn post_key(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<MailSyncMeta>, ApiError> {
    let request: CreateMailSyncKey = parse_json(body).await?;
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_transaction(&state.data_dir, |tx| {
            create_key(tx, &user.user_id, &request)
        })
    })
    .await
    .map(Json)
}

async fn delete_store(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_transaction(&state.data_dir, |tx| delete_all(tx, &user.user_id))
    })
    .await
    .map(|()| StatusCode::NO_CONTENT)
}

async fn get_changes(
    State(state): State<Arc<AccountState>>,
    Query(query): Query<FeedQuery>,
    headers: HeaderMap,
) -> Result<Json<MailSyncChanges>, ApiError> {
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_read(&state.data_dir, |conn| {
            changes(
                conn,
                &user.user_id,
                query.since.max(0),
                query.limit.unwrap_or(MAIL_SYNC_MAX_FEED_PAGE),
            )
        })
    })
    .await
    .map(Json)
}

async fn post_records(
    State(state): State<Arc<AccountState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<MailSyncWriteResult>, ApiError> {
    let batch: MailSyncBatch = parse_json(body).await?;
    let key_id = headers
        .get(MAIL_SYNC_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    run_account_blocking(move || {
        let user = authenticate_user(&state, &headers)?;
        store_sqlite::lease_transaction(&state.data_dir, |tx| {
            write_batch(
                tx,
                &user.user_id,
                key_id.as_deref(),
                &batch,
                now_secs(),
                Quota::default(),
            )
        })
    })
    .await
    .map(Json)
}

/// The mail sync routes, merged into the account router with their own body limit.
pub fn routes() -> axum::Router<Arc<AccountState>> {
    use axum::extract::DefaultBodyLimit;
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/api/account/v1/mail-sync", delete(delete_store))
        .route("/api/account/v1/mail-sync/meta", get(get_meta))
        .route("/api/account/v1/mail-sync/key", post(post_key))
        .route("/api/account/v1/mail-sync/changes", get(get_changes))
        .route(
            "/api/account/v1/mail-sync/records",
            post(post_records).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
}

#[cfg(test)]
#[path = "mail_sync_tests.rs"]
mod tests;
