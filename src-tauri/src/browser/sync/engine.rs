//! One sync cycle: pull the change feed, merge into the local stores, upload what differs.
//!
//! The pull decrypts each change with the sync key, checks it against its collection, id and
//! version, and records the version and a hash of the plaintext in the mirror. The merge runs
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

#[derive(Default)]
struct Pulled {
    bookmarks: Vec<BookmarkRecord>,
    history: Vec<HistoryUrlState>,
    ranges: Vec<ClearedRange>,
    settings: Vec<SettingRecord>,
    tabs: Vec<TabsRecord>,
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
        apply(ctx, &state, &config, pulled, &mut report)?;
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
    let mut config = state.config()?;
    loop {
        let page = ctx.server.changes(config.cursor, FEED_PAGE)?;
        for change in &page.changes {
            report.pulled += 1;
            if let Err(error) = take(state, key, &config, change, &mut pulled) {
                tracing::warn!(collection = %change.collection, id = %change.id, %error, "skipping an unreadable sync record");
                report.undecryptable += 1;
            }
        }
        config.cursor = page.cursor.max(config.cursor);
        state.set_config(&config)?;
        if !page.more {
            break;
        }
    }
    Ok(pulled)
}

/// Decrypts and parses one change, records it in the mirror and queues it for the merge.
fn take(
    state: &SyncState,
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
        return state.set_mirror(KEYS, &change.id, change.version, &sealed_hash(&sealed));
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
    state.set_mirror(
        &change.collection,
        &change.id,
        change.version,
        &hash(&canonical),
    )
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
) -> Result<(), SyncError> {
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
    Ok(())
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
