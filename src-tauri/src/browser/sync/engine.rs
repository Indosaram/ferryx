//! One sync cycle: pull the change feed, merge into the local stores, upload what differs.
//!
//! The pull decrypts each change with the sync key, checks it against its collection, id and
//! version, and queues its version and plaintext hash for the mirror. Once the merge commits into
//! the local stores, the queued mirror entries and advanced feed cursor are persisted. The merge runs
//! inside each store's own lock, so a bookmark edit or a visit recorded meanwhile is never lost.
//! The upload sends every local record whose plaintext hash differs from the mirror, naming the
//! mirrored version as `expectedVersion`; when another device wrote first the server refuses the
//! batch, the conflicting versions go into the mirror, and the cycle pulls and merges again.
//!
//! Deletes are explicit tombstones; a record missing locally is never taken as deleted.

use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::account::browser_sync::{SyncChange, SyncWrite, SyncWriteBatch, MAX_BATCH_RECORDS};
use crate::browser::library::history::{ClearedRange, HistoryError, HistoryUrlState};
use crate::vault::browser_sync_keys::SealedSyncKey;

use super::crypto::{open_record, seal_record, SyncKey};
use super::merge::{bookmark_records, merge_bookmarks, merge_history_url, merge_setting};
use super::model::{
    BookmarkRecord, HistoryRecord, SettingRecord, TabsRecord, BOOKMARKS, HISTORY,
    HISTORY_RETENTION_MS, HISTORY_UPLOAD_LIMIT, KEYS, SETTINGS, SYNCED_SETTING_KEYS, TABS,
};
use super::state::{SyncConfig, SyncState};
use super::transport::WriteFailure;
use super::{now_ms, SyncContext, SyncError, SyncReport};

const FEED_PAGE: usize = 500;
const MAX_ATTEMPTS: usize = 4;
/// Upload batches stay under this many plaintext bytes (the server caps the request body).
const MAX_BATCH_BYTES: usize = 1_500_000;

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The canonical plaintext of a record: what is encrypted and hashed.
fn encode<T: Serialize>(record: &T) -> Result<Vec<u8>, SyncError> {
    serde_json::to_vec(record).map_err(SyncError::local)
}

/// The mirror hash of a sealed key copy: stable across re-seals (age output is randomized), so
/// two devices sharing the key with a third agree and do not overwrite each other forever.
fn sealed_hash(sealed: &SealedSyncKey) -> String {
    hash(format!("{}\0{}", sealed.key_id, sealed.recipient_device_id).as_bytes())
}

fn fill(device_id: &str, local: &str) -> String {
    if device_id.is_empty() {
        local.to_string()
    } else {
        device_id.to_string()
    }
}

fn unfill(device_id: &str, local: &str) -> String {
    if device_id == local {
        String::new()
    } else {
        device_id.to_string()
    }
}

struct MirrorEntry {
    collection: String,
    id: String,
    version: i64,
    hash: String,
}

#[derive(Default)]
struct Pulled {
    bookmarks: Vec<BookmarkRecord>,
    history: Vec<HistoryUrlState>,
    ranges: Vec<ClearedRange>,
    settings: Vec<SettingRecord>,
    tabs: Vec<TabsRecord>,
    mirrors: Vec<MirrorEntry>,
    cursor: i64,
}

/// Loads the config and key and checks the account still uses that key.
fn prepare(ctx: &SyncContext, state: &SyncState) -> Result<(SyncConfig, SyncKey), SyncError> {
    let config = state.config()?;
    if !config.enabled {
        return Err(SyncError::Disabled);
    }
    let key = ctx
        .key_slot
        .load(&config.account_id)?
        .ok_or(SyncError::NeedsKey)?;
    if key.key_id() != config.key_id {
        return Err(SyncError::NeedsKey);
    }
    let meta = ctx.server.meta()?;
    if meta.account_id != config.account_id {
        return Err(SyncError::AccountChanged);
    }
    if meta.key_id.as_deref() != Some(config.key_id.as_str()) {
        return Err(SyncError::KeyChanged);
    }
    Ok((config, key))
}

/// Runs one full cycle.
///
/// # Errors
/// A [`SyncError`]; the caller records it as the last error and backs off.
pub fn sync_once(ctx: &SyncContext) -> Result<SyncReport, SyncError> {
    let state = ctx.state()?;
    let (config, key) = prepare(ctx, &state)?;
    ctx.server
        .put_device(&config.device_id, &config.device_name)?;
    let mut report = SyncReport::default();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let pulled = pull(ctx, &state, &key, &mut report)?;
        let (mirrors, cursor) = apply(ctx, &state, &config, pulled, &mut report)?;
        commit_pulled(&state, mirrors, cursor)?;
        match push(ctx, &state, &config, &key, &mut report) {
            Ok(()) => break,
            Err(WriteFailure::Conflict(conflicts)) if attempt < MAX_ATTEMPTS => {
                report.conflicts_retried += 1;
                for (collection, id, version) in conflicts {
                    state.set_mirror(&collection, &id, version, "")?;
                }
            }
            Err(WriteFailure::Conflict(_)) => return Err(SyncError::Conflict),
            Err(WriteFailure::Other(error)) => return Err(error),
        }
    }
    share_key(ctx, &state, &config, &key, &mut report);
    // History markers past the upload window can no longer reach another device.
    let horizon = now_ms().saturating_sub(HISTORY_RETENTION_MS);
    if let Err(error) = ctx
        .library
        .with_history(|history| history.prune_sync_markers(horizon))
    {
        tracing::warn!(%error, "could not prune old history sync markers");
    }
    let mut config = state.config()?;
    config.last_sync_at = Some(now_ms());
    state.set_config(&config)?;
    state.set_last_error(None)?;
    Ok(report)
}

fn pull(
    ctx: &SyncContext,
    state: &SyncState,
    key: &SyncKey,
    report: &mut SyncReport,
) -> Result<Pulled, SyncError> {
    let mut pulled = Pulled::default();
    let config = state.config()?;
    let mut cursor = config.cursor;
    loop {
        let page = ctx.server.changes(cursor, FEED_PAGE)?;
        for change in &page.changes {
            report.pulled += 1;
            if let Err(error) = take(key, &config, change, &mut pulled) {
                tracing::warn!(collection = %change.collection, id = %change.id, %error, "skipping an unreadable sync record");
                report.undecryptable += 1;
            }
        }
        cursor = page.cursor.max(cursor);
        if !page.more {
            break;
        }
    }
    pulled.cursor = cursor;
    Ok(pulled)
}

/// Persists pulled mirror entries and advances the feed cursor after `apply` succeeds.
fn commit_pulled(
    state: &SyncState,
    mirrors: Vec<MirrorEntry>,
    cursor: i64,
) -> Result<(), SyncError> {
    for entry in mirrors {
        state.set_mirror(&entry.collection, &entry.id, entry.version, &entry.hash)?;
    }
    let mut config = state.config()?;
    let next_cursor = cursor.max(config.cursor);
    if next_cursor != config.cursor {
        config.cursor = next_cursor;
        state.set_config(&config)?;
    }
    Ok(())
}

/// Decrypts and parses one change, queuing it for the merge and its mirror entry for commit.
fn take(
    key: &SyncKey,
    config: &SyncConfig,
    change: &SyncChange,
    pulled: &mut Pulled,
) -> Result<(), SyncError> {
    let blob = BASE64
        .decode(change.ciphertext.as_bytes())
        .map_err(SyncError::local)?;
    if change.collection == KEYS {
        let sealed: SealedSyncKey = serde_json::from_slice(&blob).map_err(SyncError::local)?;
        pulled.mirrors.push(MirrorEntry {
            collection: KEYS.to_string(),
            id: change.id.clone(),
            version: change.version,
            hash: sealed_hash(&sealed),
        });
        return Ok(());
    }
    let plaintext = open_record(key, &change.collection, &change.id, change.version, &blob)
        .map_err(SyncError::local)?;
    let canonical = match change.collection.as_str() {
        BOOKMARKS => {
            let record: BookmarkRecord =
                serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
            check_id(&record.id, change)?;
            let canonical = encode(&record)?;
            pulled.bookmarks.push(record);
            canonical
        }
        HISTORY => {
            let record: HistoryRecord =
                serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
            check_id(record.id(), change)?;
            let canonical = encode(&record)?;
            match record {
                HistoryRecord::Url(state) => pulled.history.push(state),
                HistoryRecord::ClearedRange(range) => pulled.ranges.push(range),
            }
            canonical
        }
        SETTINGS => {
            let record: SettingRecord =
                serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
            check_id(&record.key, change)?;
            let canonical = encode(&record)?;
            if SYNCED_SETTING_KEYS.contains(&record.key.as_str()) {
                pulled.settings.push(record);
            }
            canonical
        }
        TABS => {
            let record: TabsRecord =
                serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
            check_id(&record.device_id, change)?;
            let canonical = encode(&record)?;
            if record.device_id != config.device_id {
                pulled.tabs.push(record);
            }
            canonical
        }
        other => return Err(SyncError::Local(format!("unknown collection {other}"))),
    };
    pulled.mirrors.push(MirrorEntry {
        collection: change.collection.clone(),
        id: change.id.clone(),
        version: change.version,
        hash: hash(&canonical),
    });
    Ok(())
}

/// The plaintext must name the record it is stored as; the AEAD binding covers the server's
/// label, this covers a device that labelled a record wrongly.
fn check_id(id: &str, change: &SyncChange) -> Result<(), SyncError> {
    if id == change.id {
        Ok(())
    } else {
        Err(SyncError::Local(format!(
            "record {} names itself {id}",
            change.id
        )))
    }
}

fn apply(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
    pulled: Pulled,
    report: &mut SyncReport,
) -> Result<(Vec<MirrorEntry>, i64), SyncError> {
    let me = config.device_id.as_str();
    let now = now_ms();
    if !pulled.bookmarks.is_empty() {
        let changed = ctx
            .library
            .with_bookmarks(|store| {
                let merged = merge_bookmarks(store.tree(), &pulled.bookmarks, me, now);
                let current = store.tree();
                let differs = merged.folders != current.folders
                    || merged.bookmarks != current.bookmarks
                    || merged.tombstones != current.tombstones;
                if differs {
                    store.replace_tree(merged);
                    store.save()?;
                }
                Ok(differs)
            })
            .map_err(SyncError::local)?;
        report.bookmarks_changed |= changed;
    }
    if !pulled.history.is_empty() || !pulled.ranges.is_empty() {
        let changed = ctx
            .library
            .with_history(|history| {
                let mut ranges = history.cleared_ranges(0)?;
                ranges.extend(pulled.ranges.iter().cloned());
                let mut merged = Vec::with_capacity(pulled.history.len());
                for remote in &pulled.history {
                    let local = history.sync_get(&remote.guid)?;
                    let mut state = merge_history_url(local.as_ref(), remote, &ranges, me);
                    state.device_id = unfill(&state.device_id, me);
                    if local.as_ref() != Some(&state) {
                        merged.push(state);
                    }
                }
                let new_ranges: Vec<ClearedRange> = pulled
                    .ranges
                    .iter()
                    .map(|range| ClearedRange {
                        device_id: unfill(&range.device_id, me),
                        ..range.clone()
                    })
                    .collect();
                let changed = !merged.is_empty() || !new_ranges.is_empty();
                if changed {
                    history.sync_apply(&merged, &new_ranges)?;
                }
                Ok::<_, HistoryError>(changed)
            })
            .map_err(SyncError::local)?;
        report.history_changed |= changed;
    }
    for remote in &pulled.settings {
        let local = state.setting(&remote.key)?.map(|record| SettingRecord {
            device_id: fill(&record.device_id, me),
            ..record
        });
        let merged = merge_setting(local.as_ref(), remote);
        if local.as_ref() != Some(&merged) {
            state.put_setting(&SettingRecord {
                device_id: unfill(&merged.device_id, me),
                ..merged
            })?;
            report.settings_changed = true;
        }
    }
    for remote in &pulled.tabs {
        report.tabs_changed |= state.put_remote_tabs(remote)?;
    }
    Ok((pulled.mirrors, pulled.cursor))
}

/// Every local record as `(collection, id, canonical plaintext)`.
fn local_records(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
) -> Result<Vec<(String, String, Vec<u8>)>, SyncError> {
    let me = config.device_id.as_str();
    let mut out = Vec::new();
    let tree = ctx
        .library
        .with_bookmarks(|store| Ok(store.tree().clone()))
        .map_err(SyncError::local)?;
    for (id, record) in bookmark_records(&tree, me) {
        out.push((BOOKMARKS.to_string(), id, encode(&record)?));
    }
    let since = now_ms().saturating_sub(HISTORY_RETENTION_MS);
    let (urls, ranges) = ctx
        .library
        .with_history(|history| {
            Ok((
                history.sync_export(since, HISTORY_UPLOAD_LIMIT)?,
                history.cleared_ranges(since)?,
            ))
        })
        .map_err(SyncError::local)?;
    for url in urls {
        let record = HistoryRecord::Url(HistoryUrlState {
            device_id: fill(&url.device_id, me),
            ..url
        });
        out.push((
            HISTORY.to_string(),
            record.id().to_string(),
            encode(&record)?,
        ));
    }
    for range in ranges {
        let record = HistoryRecord::ClearedRange(ClearedRange {
            device_id: fill(&range.device_id, me),
            ..range
        });
        out.push((
            HISTORY.to_string(),
            record.id().to_string(),
            encode(&record)?,
        ));
    }
    for setting in state.settings()? {
        // A setting never changed from its default on this device has clock 0: nothing to say.
        if setting.updated_at == 0 {
            continue;
        }
        let record = SettingRecord {
            device_id: fill(&setting.device_id, me),
            ..setting
        };
        out.push((SETTINGS.to_string(), record.key.clone(), encode(&record)?));
    }
    if let Some(tabs) = state.own_tabs()? {
        let record = TabsRecord {
            device_id: me.to_string(),
            ..tabs
        };
        out.push((TABS.to_string(), me.to_string(), encode(&record)?));
    }
    Ok(out)
}

fn push(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
    key: &SyncKey,
    report: &mut SyncReport,
) -> Result<(), WriteFailure> {
    let mut pending: Vec<(SyncWrite, String)> = Vec::new();
    for (collection, id, plaintext) in local_records(ctx, state, config)? {
        let digest = hash(&plaintext);
        let (version, known) = state
            .mirror(&collection, &id)?
            .unwrap_or((0, String::new()));
        if known == digest {
            continue;
        }
        let ciphertext = seal_record(key, &collection, &id, version + 1, &plaintext);
        pending.push((
            SyncWrite {
                collection,
                id,
                expected_version: version,
                ciphertext: BASE64.encode(ciphertext),
            },
            digest,
        ));
    }
    write_all(ctx, state, &config.key_id, pending, report)
}

fn write_all(
    ctx: &SyncContext,
    state: &SyncState,
    key_id: &str,
    pending: Vec<(SyncWrite, String)>,
    report: &mut SyncReport,
) -> Result<(), WriteFailure> {
    let mut batch: Vec<(SyncWrite, String)> = Vec::new();
    let mut bytes = 0;
    let mut chunks = Vec::new();
    for item in pending {
        let size = item.0.ciphertext.len();
        if !batch.is_empty() && (batch.len() >= MAX_BATCH_RECORDS || bytes + size > MAX_BATCH_BYTES)
        {
            chunks.push(std::mem::take(&mut batch));
            bytes = 0;
        }
        bytes += size;
        batch.push(item);
    }
    if !batch.is_empty() {
        chunks.push(batch);
    }
    for chunk in chunks {
        let digests: BTreeMap<(String, String), String> = chunk
            .iter()
            .map(|(write, digest)| ((write.collection.clone(), write.id.clone()), digest.clone()))
            .collect();
        let request = SyncWriteBatch {
            records: chunk.into_iter().map(|(write, _)| write).collect(),
        };
        let result = ctx.server.write(key_id, &request)?;
        for written in result.written {
            let digest = digests
                .get(&(written.collection.clone(), written.id.clone()))
                .cloned()
                .unwrap_or_default();
            state.set_mirror(&written.collection, &written.id, written.version, &digest)?;
            report.uploaded += 1;
        }
    }
    Ok(())
}

/// Seals the key to vault devices that do not have a copy yet. Best effort: a missing daemon
/// or vault only delays sharing, it never fails the cycle.
fn share_key(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
    key: &SyncKey,
    report: &mut SyncReport,
) {
    let sealed = match ctx.broker.seal(&config.account_id, key) {
        Ok(sealed) => sealed,
        Err(error) => {
            report.key_share_error = Some(error.to_string());
            return;
        }
    };
    let mut pending = Vec::new();
    for copy in sealed {
        let digest = sealed_hash(&copy);
        let id = copy.recipient_device_id.clone();
        let (version, known) = match state.mirror(KEYS, &id) {
            Ok(entry) => entry.unwrap_or((0, String::new())),
            Err(error) => {
                report.key_share_error = Some(error.to_string());
                return;
            }
        };
        if known == digest {
            continue;
        }
        let Ok(blob) = serde_json::to_vec(&copy) else {
            continue;
        };
        pending.push((
            SyncWrite {
                collection: KEYS.to_string(),
                id,
                expected_version: version,
                ciphertext: BASE64.encode(blob),
            },
            digest,
        ));
    }
    let before = report.uploaded;
    match write_all(ctx, state, &config.key_id, pending, report) {
        Ok(()) => report.keys_shared = report.uploaded - before,
        Err(WriteFailure::Conflict(conflicts)) => {
            for (collection, id, version) in conflicts {
                let _ = state.set_mirror(&collection, &id, version, "");
            }
            report.key_share_error =
                Some("a sealed key changed on the server; retrying next cycle".into());
        }
        Err(WriteFailure::Other(error)) => report.key_share_error = Some(error.to_string()),
    }
    report.uploaded = before;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::account::browser_sync::{SyncChanges, SyncMeta, SyncWriteResult};
    use crate::browser::library::BrowserLibrary;
    use crate::browser::sync::transport::{KeyBroker, KeySlot, SyncServer};

    struct StaticServer {
        account_id: String,
        key_id: String,
        changes: Vec<SyncChange>,
        cursor: i64,
    }

    impl SyncServer for StaticServer {
        fn meta(&self) -> Result<SyncMeta, SyncError> {
            Ok(SyncMeta {
                account_id: self.account_id.clone(),
                key_id: Some(self.key_id.clone()),
                cursor: self.cursor,
                used_bytes: 0,
                record_count: self.changes.len() as u64,
                quota_bytes: 1_000_000,
                quota_records: 1_000,
                devices: Vec::new(),
                features: Vec::new(),
            })
        }

        fn put_key(
            &self,
            _expected_key_id: Option<&str>,
            _key_id: &str,
        ) -> Result<SyncMeta, SyncError> {
            unreachable!("not used in pull test")
        }

        fn put_device(&self, _device_id: &str, _name: &str) -> Result<(), SyncError> {
            Ok(())
        }

        fn delete_device(&self, _device_id: &str) -> Result<(), SyncError> {
            unreachable!("not used in pull test")
        }

        fn delete_all(&self) -> Result<(), SyncError> {
            unreachable!("not used in pull test")
        }

        fn changes(&self, since: i64, _limit: usize) -> Result<SyncChanges, SyncError> {
            if since >= self.cursor {
                return Ok(SyncChanges {
                    changes: Vec::new(),
                    cursor: self.cursor,
                    more: false,
                });
            }
            Ok(SyncChanges {
                changes: self.changes.clone(),
                cursor: self.cursor,
                more: false,
            })
        }

        fn record(&self, _collection: &str, _id: &str) -> Result<Option<SyncChange>, SyncError> {
            Ok(None)
        }

        fn write(
            &self,
            _key_id: &str,
            _batch: &SyncWriteBatch,
        ) -> Result<SyncWriteResult, WriteFailure> {
            Ok(SyncWriteResult {
                cursor: self.cursor,
                written: Vec::new(),
            })
        }
    }

    struct NoopBroker;

    impl KeyBroker for NoopBroker {
        fn device_id(&self) -> Result<String, SyncError> {
            Ok("local-device".into())
        }

        fn seal(&self, _account_id: &str, _key: &SyncKey) -> Result<Vec<SealedSyncKey>, SyncError> {
            Ok(Vec::new())
        }

        fn unseal(&self, _account_id: &str, _sealed: &SealedSyncKey) -> Result<SyncKey, SyncError> {
            unreachable!("not used in pull test")
        }
    }

    struct FixedKeySlot(SyncKey);

    impl KeySlot for FixedKeySlot {
        fn load(&self, _account_id: &str) -> Result<Option<SyncKey>, SyncError> {
            Ok(Some(SyncKey::from_bytes(*self.0.bytes())))
        }

        fn store(&self, _account_id: &str, _key: &SyncKey) -> Result<(), SyncError> {
            Ok(())
        }

        fn delete(&self, _account_id: &str) -> Result<(), SyncError> {
            Ok(())
        }
    }

    #[test]
    fn pull_does_not_advance_cursor_or_mirror_when_apply_fails() {
        let dir = tempfile::tempdir().unwrap();
        let key = SyncKey::generate();
        let key_id = key.key_id();
        let account_id = "acct-1".to_string();

        let state_path = SyncState::default_path(dir.path());
        let state = SyncState::open(&state_path).unwrap();
        state
            .set_config(&SyncConfig {
                enabled: true,
                account_id: account_id.clone(),
                account_origin: "https://account.test".into(),
                key_id: key_id.clone(),
                cursor: 0,
                device_id: "local-device".into(),
                device_name: "Local".into(),
                last_sync_at: None,
            })
            .unwrap();

        let remote_setting = SettingRecord {
            key: "homePage".into(),
            value: json!("https://home.example/"),
            updated_at: 100,
            device_id: "remote-device".into(),
            deleted: false,
        };
        let plaintext = encode(&remote_setting).unwrap();
        let ciphertext = BASE64.encode(seal_record(&key, SETTINGS, "homePage", 1, &plaintext));
        let server = Arc::new(StaticServer {
            account_id,
            key_id,
            changes: vec![SyncChange {
                collection: SETTINGS.into(),
                id: "homePage".into(),
                version: 1,
                seq: 10,
                ciphertext,
            }],
            cursor: 10,
        });

        let ctx = SyncContext {
            data_dir: dir.path().to_path_buf(),
            library: Arc::new(BrowserLibrary::new(dir.path())),
            server,
            broker: Arc::new(NoopBroker),
            key_slot: Arc::new(FixedKeySlot(key)),
        };

        // Simulate an apply() failure when committing pulled settings into local SQLite state.
        let conn = rusqlite::Connection::open(&state_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_settings_insert BEFORE INSERT ON settings
             BEGIN SELECT RAISE(ABORT, 'simulated apply failure'); END;",
        )
        .unwrap();

        let err = sync_once(&ctx).unwrap_err();
        assert!(
            matches!(err, SyncError::Local(ref msg) if msg.contains("simulated apply failure")),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            state.config().unwrap().cursor,
            0,
            "cursor must not advance when apply() fails"
        );
        assert_eq!(
            state.mirror(SETTINGS, "homePage").unwrap(),
            None,
            "mirror must not be updated when apply() fails"
        );
        assert_eq!(state.setting("homePage").unwrap(), None);

        // Removing the failure lets the retry re-pull from cursor 0, apply, and commit state.
        conn.execute_batch("DROP TRIGGER fail_settings_insert;")
            .unwrap();

        let report = sync_once(&ctx).unwrap();
        assert!(report.settings_changed, "{report:?}");
        assert_eq!(
            state.setting("homePage").unwrap().unwrap().value,
            json!("https://home.example/")
        );
        assert_eq!(state.config().unwrap().cursor, 10);
        assert!(matches!(
            state.mirror(SETTINGS, "homePage").unwrap(),
            Some((1, _))
        ));
    }
}
