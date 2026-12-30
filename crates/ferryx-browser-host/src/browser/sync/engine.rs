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

use std::collections::{BTreeMap, BTreeSet, HashMap};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::browser::library::history::{ClearedRange, HistoryError, HistoryUrlState};
use ferryx_remote_core::browser_sync::{SyncChange, SyncWrite, SyncWriteBatch, MAX_BATCH_RECORDS};
use ferryx_vault::browser_sync_keys::SealedSyncKey;

use super::crypto::{open_record, seal_record, SyncKey};
use super::merge::{bookmark_records, merge_bookmarks, merge_history_url, merge_setting};
use super::model::{
    sanitize_spaces, BookmarkRecord, HistoryRecord, SettingRecord, SharedBrowserState,
    SharedFolderRecord, SharedProfileRecord, SharedSpaceRecord, SharedSyncBatch, SharedTabRecord,
    SharedTabSection, TabEntry, TabSpace, TabsRecord, BOOKMARKS, DEFAULT_SPACE_ID, FOLDERS,
    HISTORY, HISTORY_RETENTION_MS, HISTORY_UPLOAD_LIMIT, KEYS, OFFLINE_FULL_PULL_THRESHOLD_MS,
    PRIVATE_PROFILE_ID, PROFILES, SETTINGS, SHARED_TABS, SPACES, SYNCED_SETTING_KEYS, TABS,
};
use super::shared_merge::project_shared_browser;
use super::state::{SyncConfig, SyncState};
use super::transport::WriteFailure;
use super::{now_ms, DaemonSyncMirrorEntry, SharedSyncBackend, SyncContext, SyncError, SyncReport};

const FEED_PAGE: usize = 500;
const MAX_ATTEMPTS: usize = 4;
/// Upload batches stay under this many plaintext bytes (the server caps the request body).
const MAX_BATCH_BYTES: usize = 1_500_000;
/// Safety lookback subtracted from `last_sync_at` for steady-state incremental history export
/// so same-millisecond writes or small clock adjustments are never missed.
const INCREMENTAL_HISTORY_LOOKBACK_MS: i64 = 5_000;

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

/// Whether `collection` is stored in the daemon-only cursor and `sync_mirror` inside
/// `registry.sqlite` (as opposed to the legacy `state.sqlite` mirror shared with older apps).
#[must_use]
pub fn is_daemon_collection(collection: &str) -> bool {
    !matches!(collection, BOOKMARKS | HISTORY | SETTINGS | TABS | KEYS)
}

fn is_known_collection(collection: &str, extra_known: &BTreeSet<String>) -> bool {
    matches!(
        collection,
        BOOKMARKS | HISTORY | SETTINGS | TABS | KEYS | PROFILES | SPACES | FOLDERS | SHARED_TABS
    ) || extra_known.contains(collection)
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
    shared: SharedSyncBatch,
    extra_records: Vec<(String, String, i64, Vec<u8>)>,
    mirrors: Vec<MirrorEntry>,
    daemon_mirrors: Vec<DaemonSyncMirrorEntry>,
    unseen_collections: BTreeMap<String, i64>,
    replayed_collections: Vec<String>,
    stale_offline_last_sync: Option<i64>,
    cursor: i64,
}

/// Returns the highest feed cursor already committed across `state.sqlite` and `registry.sqlite`
/// (used by the long-poll loop when parking `GET /changes?since=...&waitMs=...`).
pub fn current_feed_cursor(ctx: &SyncContext) -> Result<i64, SyncError> {
    let state_cursor = ctx.state()?.config()?.cursor;
    let daemon_cursor = match &ctx.shared {
        Some(shared) => shared.load_daemon_sync_meta()?.daemon_cursor,
        None => 0,
    };
    Ok(state_cursor.max(daemon_cursor))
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

/// Pulls, applies, and commits all pending server changes (browser + daemon collections such as
/// `vault`) without pushing local changes. Used by Step 1 (`PullAndMerge`) of the unified
/// machine-removal workflow before revoking and rotating keys.
pub(crate) fn pull_and_apply_once(ctx: &SyncContext) -> Result<SyncReport, SyncError> {
    let state = ctx.state()?;
    let (config, key) = prepare(ctx, &state)?;
    if let Some(shared) = &ctx.shared {
        let _ = shared.sync_key_id_or_reset(&config.key_id)?;
    }
    let mut report = SyncReport::default();
    let pulled = pull(ctx, &state, &key, &mut report)?;
    let applied = apply(ctx, &state, &config, &key, pulled, &mut report)?;
    commit_pulled(&state, applied.mirrors, applied.cursor)?;
    if let Some(shared) = &ctx.shared {
        shared.commit_daemon_pull(
            &applied.daemon_mirrors,
            applied.cursor,
            &applied.unseen_collections,
            &applied.replayed_collections,
        )?;
    }
    Ok(report)
}

/// Runs one full cycle.
///
/// # Errors
/// A [`SyncError`]; the caller records it as the last error and backs off.
pub fn sync_once(ctx: &SyncContext) -> Result<SyncReport, SyncError> {
    let state = ctx.state()?;
    let (config, key) = prepare(ctx, &state)?;
    if let Some(shared) = &ctx.shared {
        // Key rotation / keyId change clears the daemon-only cursor and mirror so every local
        // shared record re-uploads under the new key.
        let _ = shared.sync_key_id_or_reset(&config.key_id)?;
    }
    ctx.server
        .put_device(&config.device_id, &config.device_name)?;
    let mut report = SyncReport::default();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let pulled = pull(ctx, &state, &key, &mut report)?;
        let applied = apply(ctx, &state, &config, &key, pulled, &mut report)?;
        commit_pulled(&state, applied.mirrors, applied.cursor)?;
        if let Some(shared) = &ctx.shared {
            shared.commit_daemon_pull(
                &applied.daemon_mirrors,
                applied.cursor,
                &applied.unseen_collections,
                &applied.replayed_collections,
            )?;
        }
        // Keep writing the per-device `tabs` record for one release so older devices keep seeing
        // this machine's open spaces and tabs alongside the new shared collections.
        if let Some(shared) = &ctx.shared {
            sync_legacy_tabs_from_shared(shared.as_ref(), &state, &config)?;
        }
        let incremental_history = attempt == 1
            && applied.stale_outbound.is_none()
            && config.last_sync_at.is_some()
            && !report.history_changed;
        match push(
            ctx,
            &state,
            &config,
            &key,
            applied.stale_outbound.as_ref(),
            incremental_history,
            &mut report,
        ) {
            Ok(()) => break,
            Err(WriteFailure::Conflict(conflicts)) if attempt < MAX_ATTEMPTS => {
                report.conflicts_retried += 1;
                let now = now_ms();
                let mut legacy_conflicts = Vec::new();
                for (collection, id, version) in conflicts {
                    if is_daemon_collection(&collection) {
                        if let Some(shared) = &ctx.shared {
                            shared.set_mirror(&collection, &id, version, "", now)?;
                            continue;
                        }
                    }
                    legacy_conflicts.push((collection, id, version, String::new()));
                }
                state.set_mirrors_batch(&legacy_conflicts, None)?;
            }
            Err(WriteFailure::Conflict(_)) => return Err(SyncError::Conflict),
            Err(WriteFailure::Other(error)) => return Err(error),
        }
    }
    share_key(ctx, &state, &config, &key, &mut report);
    // History markers past the upload window can no longer reach another device.
    let now = now_ms();
    let horizon = now.saturating_sub(HISTORY_RETENTION_MS);
    if let Err(error) = ctx
        .library
        .with_history(|history| history.prune_sync_markers(horizon))
    {
        tracing::warn!(%error, "could not prune old history sync markers");
    }
    if let Some(shared) = &ctx.shared {
        if let Err(error) = shared.prune_expired_tombstones(now) {
            tracing::warn!(%error, "could not prune expired shared browser tombstones");
        }
        shared.record_daemon_sync_time(now)?;
        shared.on_extra_sync_committed(report.uploaded, report.pulled, now)?;
    }
    let mut config = state.config()?;
    config.last_sync_at = Some(now);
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
    let state_cursor = config.cursor;

    let (daemon_cursor, extra_known, replayed_set, stale_offline_last_sync, mut cursor) =
        if let Some(shared) = &ctx.shared {
            let daemon_meta = shared.load_daemon_sync_meta()?;
            let extra_known: BTreeSet<String> =
                shared.extra_known_collections().into_iter().collect();
            let mut replayed = Vec::new();
            let mut replayed_set = BTreeSet::new();
            let mut min_unseen_since: Option<i64> = None;
            for (collection, first_seq) in &daemon_meta.unseen_collection_seq {
                if is_known_collection(collection, &extra_known) {
                    replayed.push(collection.clone());
                    replayed_set.insert(collection.clone());
                    let since = first_seq.saturating_sub(1);
                    min_unseen_since = Some(min_unseen_since.map_or(since, |m| m.min(since)));
                }
            }
            pulled.replayed_collections = replayed;
            let stale_last = daemon_meta
                .last_sync_at
                .filter(|last| now_ms().saturating_sub(*last) > OFFLINE_FULL_PULL_THRESHOLD_MS);
            pulled.stale_offline_last_sync = stale_last;
            let effective_daemon_since = if stale_last.is_some() {
                0
            } else if let Some(replay_since) = min_unseen_since {
                daemon_meta.daemon_cursor.min(replay_since)
            } else {
                daemon_meta.daemon_cursor
            };
            let fetch_since = state_cursor.min(effective_daemon_since);
            (
                daemon_meta.daemon_cursor,
                extra_known,
                replayed_set,
                stale_last,
                fetch_since,
            )
        } else {
            (0, BTreeSet::new(), BTreeSet::new(), None, state_cursor)
        };

    loop {
        let page = ctx.server.changes(cursor, FEED_PAGE)?;
        for change in &page.changes {
            if !is_known_collection(&change.collection, &extra_known) {
                // Unknown collection from a newer build: advance the cursor past it so long-poll
                // does not spin forever, and remember its earliest unseen `seq` for replay once a
                // future build learns this collection.
                if ctx.shared.is_some() {
                    pulled
                        .unseen_collections
                        .entry(change.collection.clone())
                        .and_modify(|existing| *existing = (*existing).min(change.seq))
                        .or_insert(change.seq);
                }
                tracing::debug!(
                    collection = %change.collection,
                    seq = change.seq,
                    "deferring unknown sync collection"
                );
                continue;
            }
            if is_daemon_collection(&change.collection) {
                if ctx.shared.is_none() {
                    continue;
                }
                let should_process = stale_offline_last_sync.is_some()
                    || change.seq > daemon_cursor
                    || replayed_set.contains(change.collection.as_str());
                if !should_process {
                    continue;
                }
            } else {
                let should_process =
                    change.seq > state_cursor || replayed_set.contains(change.collection.as_str());
                if !should_process {
                    continue;
                }
            }
            report.pulled += 1;
            if let Err(error) = take(key, &config, change, &extra_known, &mut pulled) {
                tracing::warn!(
                    collection = %change.collection,
                    seq = change.seq,
                    %error,
                    "skipping an unreadable sync record"
                );
                report.undecryptable += 1;
            }
        }
        cursor = page.cursor.max(cursor);
        if !page.more {
            break;
        }
    }
    pulled.cursor = cursor.max(state_cursor).max(daemon_cursor);
    Ok(pulled)
}

/// Persists pulled mirror entries and advances the feed cursor after `apply` succeeds.
fn commit_pulled(
    state: &SyncState,
    mirrors: Vec<MirrorEntry>,
    cursor: i64,
) -> Result<(), SyncError> {
    let batch: Vec<(String, String, i64, String)> = mirrors
        .into_iter()
        .map(|entry| (entry.collection, entry.id, entry.version, entry.hash))
        .collect();
    state.set_mirrors_batch(&batch, Some(cursor))
}

/// Decrypts and parses one change, queuing it for the merge and its mirror entry for commit.
fn take(
    key: &SyncKey,
    config: &SyncConfig,
    change: &SyncChange,
    extra_known: &BTreeSet<String>,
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
    if is_daemon_collection(&change.collection) {
        let canonical = match change.collection.as_str() {
            PROFILES => {
                let record: SharedProfileRecord =
                    serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
                check_id(&record.profile_id, change)?;
                let canonical = encode(&record)?;
                pulled.shared.profiles.push(record);
                canonical
            }
            SPACES => {
                let record: SharedSpaceRecord =
                    serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
                check_id(&record.space_id, change)?;
                let canonical = encode(&record)?;
                pulled.shared.spaces.push(record);
                canonical
            }
            FOLDERS => {
                let record: SharedFolderRecord =
                    serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
                check_id(&record.folder_id, change)?;
                let canonical = encode(&record)?;
                pulled.shared.folders.push(record);
                canonical
            }
            SHARED_TABS => {
                let record: SharedTabRecord =
                    serde_json::from_slice(&plaintext).map_err(SyncError::local)?;
                check_id(&record.tab_id, change)?;
                let canonical = encode(&record)?;
                pulled.shared.tabs.push(record);
                canonical
            }
            other if extra_known.contains(other) => {
                let raw = plaintext.to_vec();
                pulled.extra_records.push((
                    change.collection.clone(),
                    change.id.clone(),
                    change.version,
                    raw.clone(),
                ));
                raw
            }
            other => return Err(SyncError::Local(format!("unknown collection {other}"))),
        };
        pulled.daemon_mirrors.push(DaemonSyncMirrorEntry {
            collection: change.collection.clone(),
            record_id: change.id.clone(),
            version: change.version,
            hash: hash(&canonical),
            updated_at: now_ms(),
        });
        return Ok(());
    }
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

struct Applied {
    mirrors: Vec<MirrorEntry>,
    daemon_mirrors: Vec<DaemonSyncMirrorEntry>,
    unseen_collections: BTreeMap<String, i64>,
    replayed_collections: Vec<String>,
    stale_outbound: Option<SharedSyncBatch>,
    cursor: i64,
}

fn apply(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
    key: &SyncKey,
    pulled: Pulled,
    report: &mut SyncReport,
) -> Result<Applied, SyncError> {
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

    let mut stale_outbound = None;
    if let Some(shared) = &ctx.shared {
        if let Some(last_sync_at) = pulled.stale_offline_last_sync {
            let mut full_remote = SharedBrowserState::default();
            for record in pulled.shared.profiles {
                full_remote
                    .profiles
                    .insert(record.profile_id.clone(), record);
            }
            for record in pulled.shared.spaces {
                full_remote.spaces.insert(record.space_id.clone(), record);
            }
            for record in pulled.shared.folders {
                full_remote.folders.insert(record.folder_id.clone(), record);
            }
            for record in pulled.shared.tabs {
                full_remote.tabs.insert(record.tab_id.clone(), record);
            }
            let (changed, outbound) =
                shared.reconcile_stale_offline_pull(&full_remote, last_sync_at, now)?;
            report.shared_changed |= changed;
            report.tabs_changed |= changed;
            stale_outbound = Some(outbound);
        } else if !pulled.shared.is_empty() {
            let changed = shared.merge_remote_batch(&pulled.shared, now)?;
            report.shared_changed |= changed;
            report.tabs_changed |= changed;
        }
        if !pulled.extra_records.is_empty() {
            let changed =
                shared.apply_extra_batch(&pulled.extra_records, key, ctx.server.as_ref())?;
            if changed
                && pulled.extra_records.iter().any(|(collection, ..)| {
                    collection == ferryx_remote_core::browser_sync::VAULT_COLLECTION
                })
            {
                report.vault_changed = true;
            }
        }
    }

    Ok(Applied {
        mirrors: pulled.mirrors,
        daemon_mirrors: pulled.daemon_mirrors,
        unseen_collections: pulled.unseen_collections,
        replayed_collections: pulled.replayed_collections,
        stale_outbound,
        cursor: pulled.cursor,
    })
}

/// Keeps the legacy per-device `tabs` record in `state.sqlite` in sync with `registry.sqlite`
/// for one release whenever the shared registry contains tabs or custom spaces.
fn sync_legacy_tabs_from_shared(
    shared: &dyn SharedSyncBackend,
    state: &SyncState,
    config: &SyncConfig,
) -> Result<(), SyncError> {
    let shared_state = shared.read_shared_state()?;
    let has_shared_content = !shared_state.tabs.is_empty()
        || shared_state
            .spaces
            .keys()
            .any(|space_id| space_id != DEFAULT_SPACE_ID);
    if !has_shared_content {
        return Ok(());
    }
    let projected = project_shared_browser(&shared_state);
    let spaces: Vec<TabSpace> = projected
        .spaces
        .iter()
        .map(|space| {
            let tabs = projected
                .tabs
                .iter()
                .filter(|tab| tab.space_id == space.space_id)
                .map(|tab| TabEntry {
                    url: tab.url.clone(),
                    title: tab.title.clone(),
                    section: match tab.section {
                        SharedTabSection::Favorite => "favorite".into(),
                        SharedTabSection::Pinned => "pinned".into(),
                        SharedTabSection::Today => "today".into(),
                    },
                })
                .collect();
            TabSpace {
                id: space.space_id.clone(),
                name: space.name.clone(),
                color: space.color.clone(),
                icon: space.icon.clone(),
                tabs,
            }
        })
        .collect();
    let updated_at = projected
        .tabs
        .iter()
        .map(|tab| tab.placement_stamp.wall_ms.max(tab.content_stamp.wall_ms))
        .max()
        .unwrap_or_else(now_ms);
    let _ = state.publish_own_tabs(&TabsRecord {
        device_id: config.device_id.clone(),
        device_name: config.device_name.clone(),
        updated_at,
        spaces: sanitize_spaces(spaces),
        deleted: false,
    })?;
    Ok(())
}

/// Every local legacy record as `(collection, id, canonical plaintext)`.
fn local_legacy_records(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
    incremental_history: bool,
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
    let updated_since = incremental_history.then_some(config.last_sync_at).flatten();
    let (urls, ranges) = ctx
        .library
        .with_history(|history| {
            let use_delta = match updated_since {
                Some(last_sync_at) => history
                    .last_import_at()?
                    .map_or(true, |imported_at| imported_at < last_sync_at),
                None => false,
            };
            let urls = match (use_delta, updated_since) {
                (true, Some(last_sync_at)) => history.sync_export_updated_since(
                    since,
                    last_sync_at.saturating_sub(INCREMENTAL_HISTORY_LOOKBACK_MS),
                    HISTORY_UPLOAD_LIMIT,
                )?,
                _ => history.sync_export(since, HISTORY_UPLOAD_LIMIT)?,
            };
            Ok((urls, history.cleared_ranges(since)?))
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

/// Every local shared browser record (`profiles`, `spaces`, `folders`, `sharedTabs`) from
/// `registry.sqlite`, skipping private data.
fn local_shared_records(
    shared: &dyn SharedSyncBackend,
    stale_outbound: Option<&SharedSyncBatch>,
) -> Result<Vec<(String, String, Vec<u8>)>, SyncError> {
    let mut out = Vec::new();
    let is_private = |profile_id: &str| profile_id.trim().eq_ignore_ascii_case(PRIVATE_PROFILE_ID);

    if let Some(batch) = stale_outbound {
        for record in &batch.profiles {
            if !is_private(&record.profile_id) {
                out.push((
                    PROFILES.to_string(),
                    record.profile_id.clone(),
                    encode(record)?,
                ));
            }
        }
        for record in &batch.spaces {
            if !is_private(&record.profile_id) {
                out.push((SPACES.to_string(), record.space_id.clone(), encode(record)?));
            }
        }
        for record in &batch.folders {
            out.push((
                FOLDERS.to_string(),
                record.folder_id.clone(),
                encode(record)?,
            ));
        }
        for record in &batch.tabs {
            if !is_private(&record.profile_id) {
                out.push((
                    SHARED_TABS.to_string(),
                    record.tab_id.clone(),
                    encode(record)?,
                ));
            }
        }
        return Ok(out);
    }

    let state = shared.read_shared_state()?;
    for record in state.profiles.values() {
        if !is_private(&record.profile_id) {
            out.push((
                PROFILES.to_string(),
                record.profile_id.clone(),
                encode(record)?,
            ));
        }
    }
    for record in state.spaces.values() {
        if !is_private(&record.profile_id) {
            out.push((SPACES.to_string(), record.space_id.clone(), encode(record)?));
        }
    }
    for record in state.folders.values() {
        out.push((
            FOLDERS.to_string(),
            record.folder_id.clone(),
            encode(record)?,
        ));
    }
    for record in state.tabs.values() {
        if !is_private(&record.profile_id) {
            out.push((
                SHARED_TABS.to_string(),
                record.tab_id.clone(),
                encode(record)?,
            ));
        }
    }
    Ok(out)
}

fn push(
    ctx: &SyncContext,
    state: &SyncState,
    config: &SyncConfig,
    key: &SyncKey,
    stale_outbound: Option<&SharedSyncBatch>,
    incremental_history: bool,
    report: &mut SyncReport,
) -> Result<(), WriteFailure> {
    let mut pending: Vec<(SyncWrite, String)> = Vec::new();
    let mut mirror_maps: HashMap<String, HashMap<String, (i64, String)>> = HashMap::new();
    for (collection, id, plaintext) in
        local_legacy_records(ctx, state, config, incremental_history)?
    {
        let digest = hash(&plaintext);
        let mirrors = match mirror_maps.entry(collection.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(state.load_mirror_map(&collection)?)
            }
        };
        let (version, known) = mirrors
            .get(&id)
            .map(|(version, hash)| (*version, hash.as_str()))
            .unwrap_or((0, ""));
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
    if let Some(shared) = &ctx.shared {
        for (collection, id, plaintext) in local_shared_records(shared.as_ref(), stale_outbound)? {
            let digest = hash(&plaintext);
            let (version, known) = shared
                .get_mirror(&collection, &id)?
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
        for (collection, id, plaintext) in shared.collect_extra_outbound(key)? {
            let digest = hash(&plaintext);
            let (version, known) = shared
                .get_mirror(&collection, &id)?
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
        let now = now_ms();
        let mut legacy_mirrors = Vec::new();
        for written in result.written {
            let digest = digests
                .get(&(written.collection.clone(), written.id.clone()))
                .cloned()
                .unwrap_or_default();
            if is_daemon_collection(&written.collection) {
                if let Some(shared) = &ctx.shared {
                    shared.set_mirror(
                        &written.collection,
                        &written.id,
                        written.version,
                        &digest,
                        now,
                    )?;
                    report.uploaded += 1;
                    continue;
                }
            }
            legacy_mirrors.push((written.collection, written.id, written.version, digest));
            report.uploaded += 1;
        }
        state.set_mirrors_batch(&legacy_mirrors, None)?;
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
    let sealed = if let Some(shared) = &ctx.shared {
        match shared.seal_sync_key_fenced(&config.account_id, key, ctx.server.as_ref()) {
            Ok(Some(copies)) => copies,
            Ok(None) => match ctx.broker.seal(&config.account_id, key) {
                Ok(copies) => copies,
                Err(error) => {
                    report.key_share_error = Some(error.to_string());
                    return;
                }
            },
            Err(error) => {
                // Fail closed: never fall back to an unfenced seal when the revocation fence fails.
                report.key_share_error = Some(error.to_string());
                return;
            }
        }
    } else {
        match ctx.broker.seal(&config.account_id, key) {
            Ok(sealed) => sealed,
            Err(error) => {
                report.key_share_error = Some(error.to_string());
                return;
            }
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
            let batch: Vec<(String, String, i64, String)> = conflicts
                .into_iter()
                .map(|(collection, id, version)| (collection, id, version, String::new()))
                .collect();
            let _ = state.set_mirrors_batch(&batch, None);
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
    use crate::browser::library::BrowserLibrary;
    use crate::browser::sync::transport::{KeyBroker, KeySlot, SyncServer};
    use ferryx_remote_core::browser_sync::{SyncChanges, SyncMeta, SyncWriteResult};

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
            shared: None,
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

    #[test]
    fn pull_does_not_advance_daemon_cursor_or_mirror_when_shared_merge_fails() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;

        use super::super::model::{HlcStamp, SharedTabRecord, SharedTabSection};
        use super::super::DaemonSyncMeta;

        struct FailingSharedBackend {
            fail_merge: AtomicBool,
            meta: Mutex<DaemonSyncMeta>,
            mirrors: Mutex<BTreeMap<(String, String), (i64, String)>>,
            state: Mutex<SharedBrowserState>,
        }

        impl SharedSyncBackend for FailingSharedBackend {
            fn load_daemon_sync_meta(&self) -> Result<DaemonSyncMeta, SyncError> {
                Ok(self.meta.lock().unwrap().clone())
            }
            fn sync_key_id_or_reset(&self, key_id: &str) -> Result<bool, SyncError> {
                let mut meta = self.meta.lock().unwrap();
                if meta.daemon_key_id.as_deref() == Some(key_id) {
                    return Ok(false);
                }
                meta.daemon_key_id = Some(key_id.to_string());
                meta.daemon_cursor = 0;
                meta.unseen_collection_seq.clear();
                self.mirrors.lock().unwrap().clear();
                Ok(true)
            }
            fn get_mirror(
                &self,
                collection: &str,
                id: &str,
            ) -> Result<Option<(i64, String)>, SyncError> {
                Ok(self
                    .mirrors
                    .lock()
                    .unwrap()
                    .get(&(collection.to_string(), id.to_string()))
                    .cloned())
            }
            fn set_mirror(
                &self,
                collection: &str,
                id: &str,
                version: i64,
                hash: &str,
                _updated_at: i64,
            ) -> Result<(), SyncError> {
                self.mirrors.lock().unwrap().insert(
                    (collection.to_string(), id.to_string()),
                    (version, hash.to_string()),
                );
                Ok(())
            }
            fn commit_daemon_pull(
                &self,
                mirrors: &[DaemonSyncMirrorEntry],
                new_cursor: i64,
                newly_unseen: &BTreeMap<String, i64>,
                replayed: &[String],
            ) -> Result<(), SyncError> {
                let mut m = self.mirrors.lock().unwrap();
                for entry in mirrors {
                    m.insert(
                        (entry.collection.clone(), entry.record_id.clone()),
                        (entry.version, entry.hash.clone()),
                    );
                }
                let mut meta = self.meta.lock().unwrap();
                meta.daemon_cursor = meta.daemon_cursor.max(new_cursor);
                for (col, seq) in newly_unseen {
                    meta.unseen_collection_seq
                        .entry(col.clone())
                        .and_modify(|existing| *existing = (*existing).min(*seq))
                        .or_insert(*seq);
                }
                for col in replayed {
                    meta.unseen_collection_seq.remove(col);
                }
                Ok(())
            }
            fn record_daemon_sync_time(&self, synced_at_ms: i64) -> Result<(), SyncError> {
                self.meta.lock().unwrap().last_sync_at = Some(synced_at_ms);
                Ok(())
            }
            fn read_shared_state(&self) -> Result<SharedBrowserState, SyncError> {
                Ok(self.state.lock().unwrap().clone())
            }
            fn merge_remote_batch(
                &self,
                batch: &SharedSyncBatch,
                _now_ms: i64,
            ) -> Result<bool, SyncError> {
                if self.fail_merge.load(Ordering::Acquire) {
                    return Err(SyncError::Local("simulated shared merge failure".into()));
                }
                let mut st = self.state.lock().unwrap();
                for tab in &batch.tabs {
                    st.tabs.insert(tab.tab_id.clone(), tab.clone());
                }
                Ok(!batch.is_empty())
            }
            fn reconcile_stale_offline_pull(
                &self,
                _remote: &SharedBrowserState,
                _last_sync_at: i64,
                _now_ms: i64,
            ) -> Result<(bool, SharedSyncBatch), SyncError> {
                Ok((false, SharedSyncBatch::default()))
            }
            fn prune_expired_tombstones(&self, _now_ms: i64) -> Result<usize, SyncError> {
                Ok(0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let key = SyncKey::generate();
        let key_id = key.key_id();
        let account_id = "acct-shared-fail".to_string();

        let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();
        state
            .set_config(&SyncConfig {
                enabled: true,
                account_id: account_id.clone(),
                account_origin: "https://account.test".into(),
                key_id: key_id.clone(),
                cursor: 0,
                device_id: "local-dev".into(),
                device_name: "Local".into(),
                last_sync_at: None,
            })
            .unwrap();

        let stamp = HlcStamp::new(1_000, 0, "remote-dev");
        let tab = SharedTabRecord {
            tab_id: "tab-crash-test".into(),
            space_id: DEFAULT_SPACE_ID.into(),
            profile_id: "default".into(),
            section: SharedTabSection::Today,
            folder_id: None,
            rank: "V".into(),
            url: "https://crash-safe.example/".into(),
            title: "Crash Safe".into(),
            favicon_url: None,
            engine_hint: None,
            origin_machine_id: "remote-dev".into(),
            origin_workspace_key: None,
            created_at: 1_000,
            placement_stamp: stamp.clone(),
            content_stamp: stamp,
            closed_stamp: None,
            page_state: None,
            extra: BTreeMap::new(),
        };
        let plaintext = encode(&tab).unwrap();
        let ciphertext = BASE64.encode(seal_record(
            &key,
            SHARED_TABS,
            "tab-crash-test",
            1,
            &plaintext,
        ));
        let server = Arc::new(StaticServer {
            account_id,
            key_id,
            changes: vec![SyncChange {
                collection: SHARED_TABS.into(),
                id: "tab-crash-test".into(),
                version: 1,
                seq: 15,
                ciphertext,
            }],
            cursor: 15,
        });
        let backend = Arc::new(FailingSharedBackend {
            fail_merge: AtomicBool::new(true),
            meta: Mutex::new(DaemonSyncMeta::default()),
            mirrors: Mutex::new(BTreeMap::new()),
            state: Mutex::new(SharedBrowserState::default()),
        });
        let ctx = SyncContext {
            data_dir: dir.path().to_path_buf(),
            library: Arc::new(BrowserLibrary::new(dir.path())),
            server,
            broker: Arc::new(NoopBroker),
            key_slot: Arc::new(FixedKeySlot(key)),
            shared: Some(backend.clone()),
        };

        let err = sync_once(&ctx).unwrap_err();
        assert!(
            matches!(err, SyncError::Local(ref msg) if msg.contains("simulated shared merge failure"))
        );
        assert_eq!(backend.load_daemon_sync_meta().unwrap().daemon_cursor, 0);
        assert_eq!(
            backend.get_mirror(SHARED_TABS, "tab-crash-test").unwrap(),
            None
        );

        backend.fail_merge.store(false, Ordering::Release);
        let report = sync_once(&ctx).unwrap();
        assert!(report.shared_changed);
        assert!(report.tabs_changed);
        assert_eq!(backend.load_daemon_sync_meta().unwrap().daemon_cursor, 15);
        assert!(backend
            .get_mirror(SHARED_TABS, "tab-crash-test")
            .unwrap()
            .is_some());
        assert!(backend
            .read_shared_state()
            .unwrap()
            .tabs
            .contains_key("tab-crash-test"));
    }

    #[test]
    fn incremental_history_push_converges_on_visits_deletes_and_historical_imports() {
        use std::sync::Mutex;

        use crate::browser::library::history::{history_guid, ImportedVisit};
        use ferryx_remote_core::browser_sync::SyncWritten;

        struct RecordingServer {
            account_id: String,
            key_id: String,
            written_ids: Mutex<Vec<String>>,
            versions: Mutex<HashMap<(String, String), i64>>,
        }

        impl SyncServer for RecordingServer {
            fn meta(&self) -> Result<SyncMeta, SyncError> {
                Ok(SyncMeta {
                    account_id: self.account_id.clone(),
                    key_id: Some(self.key_id.clone()),
                    cursor: 0,
                    used_bytes: 0,
                    record_count: 0,
                    quota_bytes: 1_000_000,
                    quota_records: 10_000,
                    devices: Vec::new(),
                    features: Vec::new(),
                })
            }
            fn put_key(
                &self,
                _expected_key_id: Option<&str>,
                _key_id: &str,
            ) -> Result<SyncMeta, SyncError> {
                unreachable!()
            }
            fn put_device(&self, _device_id: &str, _name: &str) -> Result<(), SyncError> {
                Ok(())
            }
            fn delete_device(&self, _device_id: &str) -> Result<(), SyncError> {
                unreachable!()
            }
            fn delete_all(&self) -> Result<(), SyncError> {
                unreachable!()
            }
            fn changes(&self, since: i64, _limit: usize) -> Result<SyncChanges, SyncError> {
                Ok(SyncChanges {
                    changes: Vec::new(),
                    cursor: since,
                    more: false,
                })
            }
            fn record(
                &self,
                _collection: &str,
                _id: &str,
            ) -> Result<Option<SyncChange>, SyncError> {
                Ok(None)
            }
            fn write(
                &self,
                _key_id: &str,
                batch: &SyncWriteBatch,
            ) -> Result<SyncWriteResult, WriteFailure> {
                let mut written = Vec::with_capacity(batch.records.len());
                let mut versions = self.versions.lock().unwrap();
                let mut log = self.written_ids.lock().unwrap();
                for rec in &batch.records {
                    let v = versions
                        .entry((rec.collection.clone(), rec.id.clone()))
                        .and_modify(|ver| *ver += 1)
                        .or_insert(1);
                    log.push(rec.id.clone());
                    written.push(SyncWritten {
                        collection: rec.collection.clone(),
                        id: rec.id.clone(),
                        version: *v,
                        seq: *v,
                    });
                }
                Ok(SyncWriteResult { cursor: 0, written })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let key = SyncKey::generate();
        let key_id = key.key_id();
        let account_id = "acct-inc".to_string();
        let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();
        state
            .set_config(&SyncConfig {
                enabled: true,
                account_id: account_id.clone(),
                account_origin: "https://account.test".into(),
                key_id: key_id.clone(),
                cursor: 0,
                device_id: "local-dev".into(),
                device_name: "Local".into(),
                last_sync_at: None,
            })
            .unwrap();

        let server = Arc::new(RecordingServer {
            account_id,
            key_id,
            written_ids: Mutex::new(Vec::new()),
            versions: Mutex::new(HashMap::new()),
        });
        let library = Arc::new(BrowserLibrary::new(dir.path()));
        let now = now_ms();
        library
            .with_history(|history| {
                history.record_visit("https://initial.example/", Some("Init"), now, false)?;
                Ok(())
            })
            .unwrap();

        let ctx = SyncContext {
            data_dir: dir.path().to_path_buf(),
            library: library.clone(),
            server: server.clone(),
            broker: Arc::new(NoopBroker),
            key_slot: Arc::new(FixedKeySlot(key)),
            shared: None,
        };

        // Initial sync uploads the initial URL and sets `last_sync_at`.
        let r1 = sync_once(&ctx).unwrap();
        assert_eq!(r1.uploaded, 1);
        assert!(state.config().unwrap().last_sync_at.is_some());

        // Steady-state cycle with no changes uploads nothing.
        let r2 = sync_once(&ctx).unwrap();
        assert_eq!(r2.uploaded, 0);

        // New visit + delete during steady-state incremental push both upload.
        library
            .with_history(|history| {
                history.record_visit("https://delta.example/", Some("Delta"), now_ms(), false)?;
                history.delete_url("https://initial.example/")?;
                Ok(())
            })
            .unwrap();
        let r3 = sync_once(&ctx).unwrap();
        assert_eq!(r3.uploaded, 2);

        // Importing a historical visit (10 days old) after `last_sync_at` triggers full-export
        // fallback via `last_import_at` so the historical visit is still uploaded.
        let ten_days_ago = now_ms().saturating_sub(10 * 86_400_000);
        library
            .with_history(|history| {
                history.import_new(&[ImportedVisit {
                    url: "https://imported-old.example/".into(),
                    title: Some("Imported Old".into()),
                    visited_at: ten_days_ago,
                    visit_count: 1,
                }])?;
                Ok(())
            })
            .unwrap();
        let r4 = sync_once(&ctx).unwrap();
        assert_eq!(r4.uploaded, 1);
        assert!(server
            .written_ids
            .lock()
            .unwrap()
            .contains(&history_guid("https://imported-old.example/")));
    }
}
