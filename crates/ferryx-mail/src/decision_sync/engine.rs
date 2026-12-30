//! The store side of sync: configuration, merge and apply.
//!
//! Secrets in the store (the session token and the sync key) are sealed with the store's
//! credential key, like mail passwords.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use ferryx_mail_core::db::DbConnection;
use ferryx_mail_proto::sync::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::client::{Client, Written};
use super::crypto::MailSyncKey;
use super::{
    journal, SyncError, CORRUPT_RECORD, KEY_CHANGED, NOT_SET_UP, RECORD_TOO_LARGE, SERVER,
    SIGNED_OUT, STORE,
};
use crate::state::AppCtx;

type Result<T> = std::result::Result<T, SyncError>;

pub(super) async fn blocking<T: Send + 'static, E>(
    ctx: &Arc<AppCtx>,
    work: impl FnOnce(&AppCtx) -> std::result::Result<T, E> + Send + 'static,
) -> Result<T>
where
    E: Into<SyncError> + Send + 'static,
{
    let ctx = Arc::clone(ctx);
    tokio::task::spawn_blocking(move || work(&ctx).map_err(Into::into))
        .await
        .map_err(|error| SyncError::new(STORE, format!("mail sync task: {error}")))?
}

fn connection(ctx: &AppCtx) -> Result<DbConnection<'_>> {
    ctx.pool
        .get()
        .map_err(|error| SyncError::new(STORE, error.to_string()))
}

pub(super) struct Config {
    pub(super) session: Option<(String, String)>,
    pub(super) key: Option<MailSyncKey>,
    user_id: Option<String>,
    cursor: i64,
    pub(super) last_synced_at: i64,
    pub(super) last_error: Option<String>,
    accounts: String,
}

fn local_key(ctx: &AppCtx) -> MailSyncKey {
    MailSyncKey::from_bytes(ctx.credential_key)
}

fn unseal(ctx: &AppCtx, id: &str, blob: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    blob.map(|blob| {
        local_key(ctx)
            .open(id, 0, &blob)
            .ok_or_else(|| SyncError::new(STORE, "a stored sync secret does not decrypt"))
    })
    .transpose()
}

pub(super) fn load(ctx: &AppCtx) -> Result<Config> {
    let conn = connection(ctx)?;
    let row = conn
        .query_row(
            "SELECT origin, session, key, user_id, cursor, last_synced_at, last_error, accounts
             FROM mail_sync_config WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                    row.get::<_, Option<Vec<u8>>>(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()?;
    let Some((origin, session, key, user_id, cursor, last_synced_at, last_error, accounts)) = row
    else {
        return Ok(Config {
            session: None,
            key: None,
            user_id: None,
            cursor: 0,
            last_synced_at: 0,
            last_error: None,
            accounts: String::new(),
        });
    };
    let token = unseal(ctx, "local-session", session)?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    let key = unseal(ctx, "local-key", key)?
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .map(MailSyncKey::from_bytes);
    Ok(Config {
        session: origin.zip(token),
        key,
        user_id,
        cursor,
        last_synced_at,
        last_error,
        accounts,
    })
}

pub(super) async fn session(ctx: &Arc<AppCtx>) -> Result<(String, String)> {
    blocking(ctx, load)
        .await?
        .session
        .ok_or_else(|| SyncError::new(SIGNED_OUT, "sign in to your Ferryx account first"))
}

fn ensure_config(conn: &Connection) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO mail_sync_config (id) VALUES (1)", [])?;
    Ok(())
}

/// Idempotently creates partial secondary indexes on `mail_sync_records` (guarded by column
/// existence via `PRAGMA table_info`) so dirty/unapplied/tombstone sync queries avoid full-table
/// scans and temporary B-tree sorts without touching schema migration version numbers.
pub(crate) fn ensure_sync_record_indexes(conn: &Connection) -> rusqlite::Result<()> {
    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(mail_sync_records)")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        rows
    };
    if cols.contains("dirty") && cols.contains("updated_at") {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_mail_sync_records_dirty \
             ON mail_sync_records(updated_at) WHERE dirty = 1;",
        )?;
    }
    if cols.contains("applied") && cols.contains("updated_at") {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_mail_sync_records_unapplied \
             ON mail_sync_records(updated_at) WHERE applied = 0;",
        )?;
    }
    if cols.contains("value")
        && cols.contains("dirty")
        && cols.contains("applied")
        && cols.contains("updated_at")
    {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_mail_sync_records_tombstones \
             ON mail_sync_records(updated_at) \
             WHERE value IS NULL AND dirty = 0 AND applied = 1;",
        )?;
    }
    Ok(())
}

pub(super) fn save_session(ctx: &AppCtx, session: Option<(&str, &str)>) -> Result<()> {
    let previous = load(ctx)?;
    // Another service is another account, whatever its user ids say.
    if let (Some((origin, _)), Some((old, _))) = (session, &previous.session) {
        if origin != old {
            forget_key(ctx)?;
        }
    }
    let conn = connection(ctx)?;
    ensure_config(&conn)?;
    match session {
        Some((origin, token)) => conn.execute(
            "UPDATE mail_sync_config SET origin = ?1, session = ?2, last_error = NULL WHERE id = 1",
            params![
                origin,
                local_key(ctx).seal("local-session", 0, token.as_bytes())
            ],
        )?,
        // The origin stays, so a later sign-in elsewhere is noticed.
        None => conn.execute(
            "UPDATE mail_sync_config SET session = NULL WHERE id = 1",
            [],
        )?,
    };
    Ok(())
}

/// Drops the key and the synced state, not the decisions stored as mail data.
pub(super) fn forget_key(ctx: &AppCtx) -> Result<()> {
    let conn = connection(ctx)?;
    let tx = conn.unchecked_transaction()?;
    ensure_config(&tx)?;
    tx.execute("DELETE FROM mail_sync_records", [])?;
    tx.execute(
        "UPDATE mail_sync_config SET key = NULL, user_id = NULL, cursor = 0, last_synced_at = 0,
             last_error = NULL, accounts = '' WHERE id = 1",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Stores a key and records what this device already holds, older than anything synced.
pub(super) fn adopt_key(ctx: &AppCtx, key: &MailSyncKey) -> Result<()> {
    forget_key(ctx)?;
    let conn = connection(ctx)?;
    let tx = conn.unchecked_transaction()?;
    journal::existing(&tx)?;
    tx.execute(
        "UPDATE mail_sync_config SET key = ?1 WHERE id = 1",
        [local_key(ctx).seal("local-key", 0, key.bytes())],
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn finished(ctx: &AppCtx, error: Option<&str>) -> Result<()> {
    let conn = connection(ctx)?;
    match error {
        Some(code) => conn.execute(
            "UPDATE mail_sync_config SET last_error = ?1 WHERE id = 1",
            [code],
        )?,
        None => conn.execute(
            "UPDATE mail_sync_config SET last_error = NULL, last_synced_at = ?1 WHERE id = 1",
            [now_ms()],
        )?,
    };
    Ok(())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

const TOMBSTONE_MS: i64 = MAIL_SYNC_TOMBSTONE_SECS as i64 * 1000;
/// Leaves room in a record for its other fields, the nonce and the tag.
const MAX_CONTENT_BYTES: usize = MAIL_SYNC_MAX_RECORD_BYTES - 1024;
/// SQL for the bytes of a record's content.
const CONTENT_BYTES: &str =
    "length(CAST(COALESCE(value, '') AS BLOB)) + length(CAST(item AS BLOB))";

/// What a record's ciphertext holds. `value` is `None` for a deletion.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    kind: String,
    /// The keyed hash of the account address; empty for what belongs to no account.
    account: String,
    item: String,
    value: Option<Value>,
    updated_at: i64,
}

/// `(account id, address)` of every account on this device.
fn accounts(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut statement = conn.prepare("SELECT id, lower(email) FROM accounts ORDER BY 2, 1")?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Turns the journal into records, newer than what each replaces.
fn drain(ctx: &AppCtx, key: &MailSyncKey, known_accounts: &str) -> Result<()> {
    let conn = connection(ctx)?;
    let tx = conn.unchecked_transaction()?;
    // An account added again lost the rows its records had been applied to.
    let present: Vec<String> = accounts(&tx)?
        .into_iter()
        .map(|(_, address)| key.account_hash(&address))
        .collect();
    for hash in present.iter().filter(|hash| {
        !known_accounts
            .split(',')
            .any(|known| known == hash.as_str())
    }) {
        tx.execute(
            "UPDATE mail_sync_records SET applied = 0 WHERE account = ?1",
            [hash],
        )?;
    }
    tx.execute(
        "UPDATE mail_sync_config SET accounts = ?1 WHERE id = 1",
        [present.join(",")],
    )?;

    let entries = {
        let mut statement =
            tx.prepare("SELECT kind, account, item, value, updated_at FROM mail_sync_journal")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (kind, address, item, value, at) in entries {
        let account = if address.is_empty() {
            String::new()
        } else {
            key.account_hash(&address)
        };
        tx.execute(
            "INSERT INTO mail_sync_records
                 (record_id, kind, account, item, value, updated_at, version, dirty, applied)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 1, 1)
             ON CONFLICT(record_id) DO UPDATE SET value = excluded.value,
                 updated_at = MAX(excluded.updated_at, mail_sync_records.updated_at + 1),
                 dirty = 1, applied = 1",
            params![
                key.record_id(&kind, &account, &item),
                kind,
                account,
                item,
                value,
                at
            ],
        )?;
    }
    tx.execute("DELETE FROM mail_sync_journal", [])?;
    tx.commit()?;
    Ok(())
}

/// Merges one record of the store: the latest change wins; a tie goes to the store, so every
/// device agrees.
fn merge(conn: &Connection, id: &str, version: i64, remote: &Payload) -> Result<()> {
    let value = remote.value.as_ref().map(Value::to_string);
    let local: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT updated_at, value FROM mail_sync_records WHERE record_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match local {
        Some((updated_at, _)) if updated_at > remote.updated_at => {
            conn.execute(
                "UPDATE mail_sync_records SET version = ?2, dirty = 1 WHERE record_id = ?1",
                params![id, version],
            )?;
        }
        // This device's own write coming back: nothing to apply again.
        Some((updated_at, ref local_value))
            if updated_at == remote.updated_at
                && local_value
                    .as_ref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    == remote.value =>
        {
            conn.execute(
                "UPDATE mail_sync_records SET version = ?2, dirty = 0 WHERE record_id = ?1",
                params![id, version],
            )?;
        }
        _ => {
            conn.execute(
                "INSERT INTO mail_sync_records
                     (record_id, kind, account, item, value, updated_at, version, dirty, applied)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0)
                 ON CONFLICT(record_id) DO UPDATE SET value = excluded.value,
                     updated_at = excluded.updated_at, version = excluded.version,
                     dirty = 0, applied = 0",
                params![
                    id,
                    remote.kind,
                    remote.account,
                    remote.item,
                    value,
                    remote.updated_at,
                    version
                ],
            )?;
        }
    }
    Ok(())
}

fn decode(key: &MailSyncKey, change: &MailSyncChange) -> Option<Payload> {
    let blob = BASE64.decode(&change.ciphertext).ok()?;
    let plaintext = key.open(&change.id, change.version, &blob)?;
    let payload: Payload = serde_json::from_slice(&plaintext).ok()?;
    let id = key.record_id(&payload.kind, &payload.account, &payload.item);
    (id == change.id).then_some(payload)
}

/// Merges the feed from `since` and returns how many records could not be read. With `full`,
/// `since` is 0 and a synced record the store no longer has was deleted long ago.
async fn pull(
    ctx: &Arc<AppCtx>,
    client: &Client,
    key: &MailSyncKey,
    mut since: i64,
    full: bool,
) -> Result<usize> {
    let mut seen = HashSet::new();
    let mut unreadable = 0;
    loop {
        let page = client.changes(since).await?;
        since = page.cursor;
        let more = page.more;
        seen.extend(page.changes.iter().map(|change| change.id.clone()));
        let key = key.clone();
        unreadable += blocking(ctx, move |ctx| -> Result<usize> {
            let conn = connection(ctx)?;
            let tx = conn.unchecked_transaction()?;
            let mut unreadable = 0;
            for change in &page.changes {
                match decode(&key, change) {
                    Some(payload) => merge(&tx, &change.id, change.version, &payload)?,
                    None => unreadable += 1,
                }
            }
            tx.execute(
                "UPDATE mail_sync_config SET cursor = ?1 WHERE id = 1",
                [page.cursor],
            )?;
            tx.commit()?;
            Ok(unreadable)
        })
        .await?;
        if !more {
            break;
        }
    }
    if full {
        blocking(ctx, move |ctx| -> Result<()> {
            let conn = connection(ctx)?;
            let tx = conn.unchecked_transaction()?;
            let synced = {
                let mut statement =
                    tx.prepare("SELECT record_id FROM mail_sync_records WHERE dirty = 0")?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            for id in synced.iter().filter(|id| !seen.contains(*id)) {
                tx.execute(
                    "UPDATE mail_sync_records SET value = NULL, version = 0, applied = 0
                     WHERE record_id = ?1",
                    [id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    }
    Ok(unreadable)
}

/// Writes every changed record. `false` when another device wrote first: pull and try again.
async fn push(ctx: &Arc<AppCtx>, client: &Client, key: &MailSyncKey) -> Result<bool> {
    loop {
        let sealing = key.clone();
        let batch = blocking(ctx, move |ctx| -> Result<MailSyncBatch> {
            let conn = connection(ctx)?;
            // A record over the service's limit would have the whole batch refused; it stays
            // here and `sync` reports it.
            let mut statement = conn.prepare(&format!(
                "SELECT record_id, kind, account, item, value, updated_at, version
                 FROM mail_sync_records WHERE dirty = 1 AND {CONTENT_BYTES} <= ?2
                 ORDER BY updated_at LIMIT ?1"
            ))?;
            let rows = statement
                .query_map(
                    params![MAIL_SYNC_MAX_BATCH_RECORDS, MAX_CONTENT_BYTES],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            Payload {
                                kind: row.get(1)?,
                                account: row.get(2)?,
                                item: row.get(3)?,
                                value: row
                                    .get::<_, Option<String>>(4)?
                                    .and_then(|raw| serde_json::from_str(&raw).ok()),
                                updated_at: row.get(5)?,
                            },
                            row.get::<_, i64>(6)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let records = rows
                .into_iter()
                .map(|(id, payload, version)| -> Result<MailSyncWrite> {
                    let plaintext = serde_json::to_vec(&payload)?;
                    Ok(MailSyncWrite {
                        ciphertext: BASE64.encode(sealing.seal(&id, version + 1, &plaintext)),
                        deleted: payload.value.is_none(),
                        expected_version: version,
                        id,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(MailSyncBatch { records })
        })
        .await?;
        if batch.records.is_empty() {
            return Ok(true);
        }
        match client.write(&key.key_id(), &batch).await? {
            Written::Done(result) => {
                blocking(ctx, move |ctx| -> Result<()> {
                    let conn = connection(ctx)?;
                    let tx = conn.unchecked_transaction()?;
                    for written in &result.written {
                        tx.execute(
                            "UPDATE mail_sync_records SET version = ?2, dirty = 0
                             WHERE record_id = ?1",
                            params![written.id, written.version],
                        )?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await?;
            }
            Written::Conflict(conflicts) => {
                // A record the store dropped (an old tombstone) is written as new.
                blocking(ctx, move |ctx| -> Result<()> {
                    let conn = connection(ctx)?;
                    for (id, current) in &conflicts {
                        if *current == 0 {
                            conn.execute(
                                "UPDATE mail_sync_records SET version = 0 WHERE record_id = ?1",
                                [id],
                            )?;
                        }
                    }
                    Ok(())
                })
                .await?;
                return Ok(false);
            }
        }
    }
}

pub(super) async fn sync(ctx: &Arc<AppCtx>) -> Result<()> {
    let config = blocking(ctx, load).await?;
    let Some((origin, token)) = config.session else {
        return Err(SyncError::new(SIGNED_OUT, "no account session"));
    };
    let Some(key) = config.key else {
        return Err(SyncError::new(NOT_SET_UP, "this device holds no key"));
    };
    let client = Client::new(&origin, &token)?;
    let meta = client.meta().await?;
    let another_account = config
        .user_id
        .as_ref()
        .is_some_and(|user| *user != meta.account_id);
    if another_account || meta.key_id.as_deref() != Some(key.key_id().as_str()) {
        blocking(ctx, forget_key).await?;
        return Err(SyncError::new(
            KEY_CHANGED,
            "the account no longer uses this device's key",
        ));
    }
    let draining = key.clone();
    let known = config.accounts;
    let user = meta.account_id;
    blocking(ctx, move |ctx| -> Result<()> {
        {
            let conn = connection(ctx)?;
            ensure_sync_record_indexes(&conn)?;
            conn.execute(
                "UPDATE mail_sync_config SET user_id = ?1 WHERE id = 1",
                [user],
            )?;
        }
        drain(ctx, &draining, &known)
    })
    .await?;

    // Away longer than tombstones are kept: deletions may be gone from the feed.
    let full = config.last_synced_at > 0 && now_ms() - config.last_synced_at > TOMBSTONE_MS;
    let mut unreadable = 0;
    let mut pushed = false;
    for attempt in 0..3 {
        let resync = full && attempt == 0;
        let since = if resync {
            0
        } else {
            blocking(ctx, load).await?.cursor
        };
        unreadable += pull(ctx, &client, &key, since, resync).await?;
        pushed = match push(ctx, &client, &key).await {
            Ok(pushed) => pushed,
            // A full store must not keep this device from receiving.
            Err(error) => {
                apply_blocking(ctx, key.clone()).await?;
                return Err(error);
            }
        };
        if pushed {
            break;
        }
    }
    apply_blocking(ctx, key).await?;
    if !pushed {
        return Err(SyncError::new(
            SERVER,
            "the store kept changing while writing",
        ));
    }
    if unreadable > 0 {
        return Err(SyncError::new(
            CORRUPT_RECORD,
            format!("{unreadable} synced records could not be read"),
        ));
    }
    let oversized = blocking(ctx, |ctx| -> Result<i64> {
        Ok(connection(ctx)?.query_row(
            &format!(
                "SELECT COUNT(*) FROM mail_sync_records
                 WHERE dirty = 1 AND {CONTENT_BYTES} > ?1"
            ),
            [MAX_CONTENT_BYTES],
            |row| row.get(0),
        )?)
    })
    .await?;
    if oversized > 0 {
        return Err(SyncError::new(
            RECORD_TOO_LARGE,
            format!("{oversized} records are too large to sync"),
        ));
    }
    Ok(())
}

async fn apply_blocking(ctx: &Arc<AppCtx>, key: MailSyncKey) -> Result<()> {
    blocking(ctx, move |ctx| apply(ctx, &key)).await
}

/// Writes the records other devices changed into the mail data. A record whose account or
/// message is not on this device yet waits.
fn apply(ctx: &AppCtx, key: &MailSyncKey) -> Result<()> {
    let applied = {
        let conn = connection(ctx)?;
        ensure_sync_record_indexes(&conn)?;
        let tx = conn.unchecked_transaction()?;
        let by_hash: HashMap<String, (String, String)> = accounts(&tx)?
            .into_iter()
            .map(|(id, address)| (key.account_hash(&address), (id, address)))
            .collect();
        let pending = {
            let mut statement = tx.prepare(
                "SELECT record_id, kind, account, item, value FROM mail_sync_records
                 WHERE applied = 0 ORDER BY updated_at",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut applied = 0;
        for (id, kind, account, item, value) in pending {
            let (account_id, address) = match by_hash.get(&account) {
                Some((account_id, address)) => (Some(account_id.as_str()), address.as_str()),
                None if account.is_empty() => (None, ""),
                None => continue,
            };
            // Changed here since the journal was drained: that change is the newer one.
            let changed_here: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM mail_sync_journal
                     WHERE kind = ?1 AND account = ?2 AND item = ?3)",
                params![kind, address, item],
                |row| row.get(0),
            )?;
            let value: Option<Value> = value.and_then(|raw| serde_json::from_str(&raw).ok());
            if changed_here || !apply_one(&tx, &kind, account_id, &item, value.as_ref())? {
                continue;
            }
            tx.execute(
                "UPDATE mail_sync_records SET applied = 1 WHERE record_id = ?1",
                [id],
            )?;
            applied += 1;
        }
        tx.execute(
            "DELETE FROM mail_sync_records
             WHERE value IS NULL AND dirty = 0 AND applied = 1 AND updated_at < ?1",
            [now_ms() - TOMBSTONE_MS],
        )?;
        tx.commit()?;
        applied
    };
    if applied > 0 {
        crate::ffi::emit_unread_changed_for_ctx(ctx);
    }
    Ok(())
}

/// `false` when the record has to wait for its message.
fn apply_one(
    conn: &Connection,
    kind: &str,
    account_id: Option<&str>,
    item: &str,
    value: Option<&Value>,
) -> Result<bool> {
    let text = |name: &str| value.and_then(|v| v[name].as_str()).unwrap_or_default();
    let number = |name: &str| value.and_then(|v| v[name].as_i64()).unwrap_or_default();
    match (kind, account_id) {
        (journal::SNOOZE | journal::REMINDER, Some(account_id)) => {
            let column = if kind == journal::SNOOZE {
                "snoozed_until"
            } else {
                "reminder_at"
            };
            // A time already past came due on the device that set it.
            let at = value.map(|_| text("at")).filter(|at| {
                chrono::DateTime::parse_from_rfc3339(at)
                    .ok()
                    .is_none_or(|at| at > chrono::Utc::now())
            });
            let rows = conn.execute(
                &format!(
                    "UPDATE emails SET {column} = ?1 WHERE account_id = ?2
                     AND COALESCE(NULLIF(message_id, ''), remote_id) = ?3"
                ),
                params![at, account_id, item],
            )?;
            Ok(rows > 0 || at.is_none())
        }
        (journal::MUTE, Some(account_id)) => {
            if value.is_some() {
                conn.execute(
                    "INSERT OR IGNORE INTO muted_threads (id, account_id, thread_id)
                     VALUES (?1, ?2, ?3)",
                    params![uuid::Uuid::new_v4().to_string(), account_id, item],
                )?;
            } else {
                conn.execute(
                    "DELETE FROM muted_threads WHERE account_id = ?1 AND thread_id = ?2",
                    params![account_id, item],
                )?;
            }
            Ok(true)
        }
        (journal::SENDER, Some(account_id)) => {
            if matches!(text("status"), "approved" | "blocked") {
                conn.execute(
                    "INSERT INTO sender_screening
                         (account_id, sender_email, status, first_seen_at, decided_at)
                     VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
                         strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
                     ON CONFLICT(account_id, sender_email) DO UPDATE SET
                         status = excluded.status, decided_at = excluded.decided_at",
                    params![account_id, item, text("status")],
                )?;
            }
            Ok(true)
        }
        (journal::RULE, Some(account_id)) => {
            if value.is_some() {
                conn.execute(
                    "INSERT INTO mail_rules (id, account_id, name, priority, is_enabled,
                         conditions_json, actions_json, stop_processing, revision)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(id) DO UPDATE SET name = excluded.name,
                         priority = excluded.priority, is_enabled = excluded.is_enabled,
                         conditions_json = excluded.conditions_json,
                         actions_json = excluded.actions_json,
                         stop_processing = excluded.stop_processing,
                         revision = excluded.revision, updated_at = datetime('now')",
                    params![
                        item,
                        account_id,
                        text("name"),
                        number("priority"),
                        number("isEnabled"),
                        text("conditions"),
                        text("actions"),
                        number("stopProcessing"),
                        number("revision"),
                    ],
                )?;
            } else {
                conn.execute("DELETE FROM mail_rules WHERE id = ?1", [item])?;
            }
            Ok(true)
        }
        (journal::TEMPLATE, _) => {
            if value.is_some() {
                conn.execute(
                    "INSERT INTO email_templates (id, name, subject, body_html, body_text)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(id) DO UPDATE SET name = excluded.name,
                         subject = excluded.subject, body_html = excluded.body_html,
                         body_text = excluded.body_text, updated_at = datetime('now')",
                    params![
                        item,
                        text("name"),
                        text("subject"),
                        text("bodyHtml"),
                        text("bodyText")
                    ],
                )?;
            } else {
                conn.execute("DELETE FROM email_templates WHERE id = ?1", [item])?;
            }
            Ok(true)
        }
        (journal::SIGNATURE, account_id) => {
            if value.is_none() {
                conn.execute(
                    "DELETE FROM signatures WHERE id = ?1 AND account_id IS ?2",
                    params![item, account_id],
                )?;
                return Ok(true);
            }
            let is_default = number("isDefault") != 0;
            if is_default {
                conn.execute(
                    "UPDATE signatures SET is_default = 0 WHERE account_id IS ?1",
                    params![account_id],
                )?;
            }
            conn.execute(
                "INSERT INTO signatures (id, account_id, name, body_html, body_text, is_default)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET account_id = excluded.account_id,
                     name = excluded.name, body_html = excluded.body_html,
                     body_text = excluded.body_text, is_default = excluded.is_default,
                     updated_at = datetime('now')",
                params![
                    item,
                    account_id,
                    text("name"),
                    text("bodyHtml"),
                    text("bodyText"),
                    is_default
                ],
            )?;
            Ok(true)
        }
        (journal::ALERT, Some(account_id)) => {
            if let Some(rule) = value.and_then(|value| {
                serde_json::from_value::<crate::alert_policy::AlertRule>(value.clone()).ok()
            }) {
                crate::alert_policy::store_synced_rule(conn, account_id, rule)?;
            }
            Ok(true)
        }
        // A kind a newer version syncs stays stored until this device can read it.
        _ => Ok(false),
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    fn create_records_table(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE mail_sync_records (
                record_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                account TEXT NOT NULL,
                item TEXT NOT NULL,
                value TEXT,
                updated_at INTEGER NOT NULL,
                version INTEGER NOT NULL,
                dirty INTEGER NOT NULL,
                applied INTEGER NOT NULL
            );",
        )
        .unwrap();
    }

    fn query_plan(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows
    }

    #[test]
    fn ensure_sync_record_indexes_eliminates_full_scans_and_temp_btrees() {
        let conn = Connection::open_in_memory().unwrap();
        create_records_table(&conn);
        ensure_sync_record_indexes(&conn).unwrap();
        // Idempotent second call.
        ensure_sync_record_indexes(&conn).unwrap();

        let q1 = format!(
            "SELECT record_id, kind, account, item, value, updated_at, version
             FROM mail_sync_records WHERE dirty = 1 AND {CONTENT_BYTES} <= 65536
             ORDER BY updated_at LIMIT 50"
        );
        let p1 = query_plan(&conn, &q1);
        assert!(
            p1.iter().any(|l| l.contains("idx_mail_sync_records_dirty")),
            "q1 plan: {p1:?}"
        );
        assert!(
            !p1.iter().any(|l| l.contains("TEMP B-TREE")),
            "q1 must not use TEMP B-TREE: {p1:?}"
        );

        let q2 = format!(
            "SELECT COUNT(*) FROM mail_sync_records WHERE dirty = 1 AND {CONTENT_BYTES} > 65536"
        );
        let p2 = query_plan(&conn, &q2);
        assert!(
            p2.iter().any(|l| l.contains("idx_mail_sync_records_dirty")),
            "q2 plan: {p2:?}"
        );

        let q3 = "SELECT record_id, kind, account, item, value FROM mail_sync_records \
                  WHERE applied = 0 ORDER BY updated_at";
        let p3 = query_plan(&conn, q3);
        assert!(
            p3.iter()
                .any(|l| l.contains("idx_mail_sync_records_unapplied")),
            "q3 plan: {p3:?}"
        );
        assert!(
            !p3.iter().any(|l| l.contains("TEMP B-TREE")),
            "q3 must not use TEMP B-TREE: {p3:?}"
        );

        let q4 = "DELETE FROM mail_sync_records \
                  WHERE value IS NULL AND dirty = 0 AND applied = 1 AND updated_at < 1700000000000";
        let p4 = query_plan(&conn, q4);
        assert!(
            p4.iter()
                .any(|l| l.contains("idx_mail_sync_records_tombstones")),
            "q4 plan: {p4:?}"
        );
    }

    #[test]
    fn ensure_sync_record_indexes_tolerates_missing_or_partial_legacy_schema() {
        let empty = Connection::open_in_memory().unwrap();
        ensure_sync_record_indexes(&empty).unwrap();

        let partial = Connection::open_in_memory().unwrap();
        partial
            .execute_batch(
                "CREATE TABLE mail_sync_records (record_id TEXT PRIMARY KEY, updated_at INTEGER NOT NULL);",
            )
            .unwrap();
        ensure_sync_record_indexes(&partial).unwrap();
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_decision_sync_4queries_100k() {
        let conn = Connection::open_in_memory().unwrap();
        create_records_table(&conn);
        ensure_sync_record_indexes(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO mail_sync_records
                     (record_id, kind, account, item, value, updated_at, version, dirty, applied)
                     VALUES (?1, 'snooze', 'acct', ?2, ?3, ?4, 1, ?5, ?6)",
                )
                .unwrap();
            for i in 0..100_000_i64 {
                let dirty = i64::from(i < 2);
                let applied = i64::from(i != 2);
                let value: Option<&str> = if i >= 3 && i < 5 {
                    None
                } else {
                    Some("{\"at\":\"2026-12-30T10:00:00Z\"}")
                };
                let updated_at = if i >= 3 && i < 5 {
                    100
                } else {
                    1_700_000_000_000 + i
                };
                stmt.execute(params![
                    format!("rec-{i}"),
                    format!("item-{i}"),
                    value,
                    updated_at,
                    dirty,
                    applied
                ])
                .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }
        let q1 = format!(
            "SELECT record_id, kind, account, item, value, updated_at, version
             FROM mail_sync_records WHERE dirty = 1 AND {CONTENT_BYTES} <= ?2
             ORDER BY updated_at LIMIT ?1"
        );
        let q2 = format!(
            "SELECT COUNT(*) FROM mail_sync_records WHERE dirty = 1 AND {CONTENT_BYTES} > ?1"
        );
        let q3 = "SELECT record_id, kind, account, item, value FROM mail_sync_records \
                  WHERE applied = 0 ORDER BY updated_at";
        let q4 = "DELETE FROM mail_sync_records \
                  WHERE value IS NULL AND dirty = 0 AND applied = 1 AND updated_at < ?1";

        let t0 = std::time::Instant::now();
        for _ in 0..50 {
            let mut s1 = conn.prepare_cached(&q1).unwrap();
            let c1 = s1
                .query_map(params![50_i64, 65536_i64], |r| r.get::<_, String>(0))
                .unwrap()
                .count();
            assert_eq!(c1, 2);
            let c2: i64 = conn.query_row(&q2, [65536_i64], |r| r.get(0)).unwrap();
            assert_eq!(c2, 0);
            let mut s3 = conn.prepare_cached(q3).unwrap();
            let c3 = s3.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
            assert_eq!(c3, 1);
            let _ = conn.execute(q4, [50_i64]).unwrap();
        }
        let avg_us = t0.elapsed().as_micros() as f64 / 50.0;
        println!("10WH_BENCH decision_sync_4queries_100k avg_us={avg_us:.2}");
    }
}
