//! Validation, deterministic CRDT merge rules, read-time unstamped repairs, tombstone TTL
//! pruning, offline > 180d reconciliation, and local HLC mutation helpers for shared browser
//! sync (`profiles`, `spaces`, `folders`, `sharedTabs`).
//!
//! Design invariants:
//! * Every per-record merge (`merge_profile`, `merge_space`, `merge_folder`, `merge_tab`) is a
//!   commutative, associative, idempotent join-semilattice operation, so replicas converge to
//!   bit-for-bit identical [`SharedBrowserState`] regardless of message delivery order.
//! * `SharedTabRecord` merges placement (`spaceId`, `profileId`, `section`, `folderId`, `rank`)
//!   and content (`url`, `title`, `faviconUrl`, `engineHint`, `pageState`, `extra`) as independent
//!   LWW registers, so a concurrent move and navigation both survive.
//! * Closing a tab (`closedStamp`) is final for that `tabId` and beats any placement or content
//!   stamp; reopening creates a new `tabId`.
//! * Repairs (favorites > [`MAX_FAVORITES`] overflow to `pinned`, tabs/folders of a deleted Space
//!   projected to the first remaining Space, tabs of a deleted folder clearing `folderId`, folder
//!   parent cycles or missing parents reading as top level, deleted profile's spaces reading as
//!   profile `"default"`) are pure unstamped read projections via [`project_shared_browser`] and
//!   are never written back as edits.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::hlc::{HlcClock, HlcStamp};
use super::model::{
    is_safe_favicon_url, is_syncable_shared_tab_url, SharedBrowserState, SharedFolderRecord,
    SharedProfileRecord, SharedSpaceRecord, SharedSyncBatch, SharedTabRecord, SharedTabSection,
    TabPageState, DEFAULT_PROFILE_ID, DEFAULT_PROFILE_NAME, DEFAULT_SPACE_COLOR, DEFAULT_SPACE_ID,
    DEFAULT_SPACE_NAME, MAX_FAVORITES, OFFLINE_FULL_PULL_THRESHOLD_MS, PRIVATE_PROFILE_ID,
    SHARED_TOMBSTONE_TTL_MS,
};
use super::rank::{cmp_rank_and_id, is_valid_rank, rank_initial, RankError};

const MAX_ID_LEN: usize = 128;
const MAX_WORKSPACE_KEY_LEN: usize = 256;

/// Why an incoming shared record was skipped during validation/merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedRecordRejection {
    /// Disallowed or unsafe URL scheme (such as `javascript:` or `file://`).
    UnsafeUrl,
    /// Private profile, space, or tab (private browsing state is never synced).
    PrivateScope,
    /// Attempt to delete built-in `"default"` profile or `"space-default"`.
    ProtectedDelete,
    /// Missing/invalid id, stamp, name, rank, or non-finite numeric fields.
    Malformed,
}

/// Counts of applied and skipped records from a shared merge pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedMergeStats {
    pub applied_profiles: usize,
    pub applied_spaces: usize,
    pub applied_folders: usize,
    pub applied_tabs: usize,
    pub skipped_unsafe_url: usize,
    pub skipped_private: usize,
    pub skipped_protected_delete: usize,
    pub skipped_malformed: usize,
}

impl SharedMergeStats {
    #[must_use]
    pub fn applied(&self) -> usize {
        self.applied_profiles + self.applied_spaces + self.applied_folders + self.applied_tabs
    }

    #[must_use]
    pub fn skipped(&self) -> usize {
        self.skipped_unsafe_url
            + self.skipped_private
            + self.skipped_protected_delete
            + self.skipped_malformed
    }

    fn record_rejection(&mut self, rejection: SharedRecordRejection) {
        match rejection {
            SharedRecordRejection::UnsafeUrl => self.skipped_unsafe_url += 1,
            SharedRecordRejection::PrivateScope => self.skipped_private += 1,
            SharedRecordRejection::ProtectedDelete => self.skipped_protected_delete += 1,
            SharedRecordRejection::Malformed => self.skipped_malformed += 1,
        }
    }
}

/// Errors returned by local mutation helpers when an invariant is violated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SharedMutationError {
    #[error("protected built-in record cannot be deleted: {0}")]
    ProtectedRecord(&'static str),
    #[error("private browser data is never synced")]
    PrivateNotSyncable,
    #[error("only http:// and https:// URLs may be synced")]
    UnsafeUrl,
    #[error("record not found")]
    NotFound,
    #[error("closed tabs cannot be modified; reopen with a new tabId")]
    AlreadyClosed,
    #[error("record name cannot be empty")]
    InvalidName,
    #[error("invalid fractional rank: {0}")]
    InvalidRank(#[from] RankError),
    #[error("invalid record identifier")]
    InvalidId,
    #[error("page state scroll and zoom values must be finite with positive zoom")]
    InvalidPageState,
}

fn is_valid_record_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn is_private_profile(profile_id: &str) -> bool {
    profile_id.trim().eq_ignore_ascii_case(PRIVATE_PROFILE_ID)
}

/// Validates a [`SharedProfileRecord`] before merging.
///
/// # Errors
/// Returns [`SharedRecordRejection`] if the profile is private, attempts to delete `"default"`,
/// or is malformed.
pub fn validate_profile(record: &SharedProfileRecord) -> Result<(), SharedRecordRejection> {
    if !is_valid_record_id(&record.profile_id) {
        return Err(SharedRecordRejection::Malformed);
    }
    if is_private_profile(&record.profile_id) {
        return Err(SharedRecordRejection::PrivateScope);
    }
    if record.profile_id == DEFAULT_PROFILE_ID && record.deleted_stamp.is_some() {
        return Err(SharedRecordRejection::ProtectedDelete);
    }
    if !record.updated_stamp.is_valid() {
        return Err(SharedRecordRejection::Malformed);
    }
    if record
        .deleted_stamp
        .as_ref()
        .is_some_and(|stamp| !stamp.is_valid())
    {
        return Err(SharedRecordRejection::Malformed);
    }
    if record.deleted_stamp.is_none() {
        if record.name.trim().is_empty() {
            return Err(SharedRecordRejection::Malformed);
        }
        if !record.rank.is_empty() && !is_valid_rank(&record.rank) {
            return Err(SharedRecordRejection::Malformed);
        }
    }
    Ok(())
}

/// Validates a [`SharedSpaceRecord`] before merging.
///
/// # Errors
/// Returns [`SharedRecordRejection`] if the space uses the private profile, attempts to delete
/// `"space-default"`, or is malformed.
pub fn validate_space(record: &SharedSpaceRecord) -> Result<(), SharedRecordRejection> {
    if !is_valid_record_id(&record.space_id) {
        return Err(SharedRecordRejection::Malformed);
    }
    if record.space_id == DEFAULT_SPACE_ID && record.deleted_stamp.is_some() {
        return Err(SharedRecordRejection::ProtectedDelete);
    }
    if is_private_profile(&record.profile_id) {
        return Err(SharedRecordRejection::PrivateScope);
    }
    if !record.updated_stamp.is_valid() {
        return Err(SharedRecordRejection::Malformed);
    }
    if record
        .deleted_stamp
        .as_ref()
        .is_some_and(|stamp| !stamp.is_valid())
    {
        return Err(SharedRecordRejection::Malformed);
    }
    if record.deleted_stamp.is_none() {
        if record.name.trim().is_empty() {
            return Err(SharedRecordRejection::Malformed);
        }
        if !record.rank.is_empty() && !is_valid_rank(&record.rank) {
            return Err(SharedRecordRejection::Malformed);
        }
    }
    Ok(())
}

/// Validates a [`SharedFolderRecord`] before merging.
///
/// # Errors
/// Returns [`SharedRecordRejection`] if the folder id, space id, stamps, name, or rank are
/// invalid.
pub fn validate_folder(record: &SharedFolderRecord) -> Result<(), SharedRecordRejection> {
    if !is_valid_record_id(&record.folder_id) {
        return Err(SharedRecordRejection::Malformed);
    }
    if !record.updated_stamp.is_valid() {
        return Err(SharedRecordRejection::Malformed);
    }
    if record
        .deleted_stamp
        .as_ref()
        .is_some_and(|stamp| !stamp.is_valid())
    {
        return Err(SharedRecordRejection::Malformed);
    }
    if record.deleted_stamp.is_none() {
        if !is_valid_record_id(&record.space_id) || record.name.trim().is_empty() {
            return Err(SharedRecordRejection::Malformed);
        }
        if record
            .parent_id
            .as_deref()
            .is_some_and(|parent_id| !is_valid_record_id(parent_id))
        {
            return Err(SharedRecordRejection::Malformed);
        }
        if !record.rank.is_empty() && !is_valid_rank(&record.rank) {
            return Err(SharedRecordRejection::Malformed);
        }
    }
    Ok(())
}

/// Validates a [`SharedTabRecord`] before merging.
///
/// Rejects `javascript:`, `file://`, and any non-`http(s)` URLs with
/// [`SharedRecordRejection::UnsafeUrl`], private tabs with
/// [`SharedRecordRejection::PrivateScope`], and malformed ids/stamps/ranks/page state with
/// [`SharedRecordRejection::Malformed`].
///
/// # Errors
/// Returns [`SharedRecordRejection`] on any rejected tab record.
pub fn validate_tab(record: &SharedTabRecord) -> Result<(), SharedRecordRejection> {
    if !is_valid_record_id(&record.tab_id) {
        return Err(SharedRecordRejection::Malformed);
    }
    if is_private_profile(&record.profile_id) {
        return Err(SharedRecordRejection::PrivateScope);
    }
    if !record.placement_stamp.is_valid() || !record.content_stamp.is_valid() {
        return Err(SharedRecordRejection::Malformed);
    }
    if record
        .closed_stamp
        .as_ref()
        .is_some_and(|stamp| !stamp.is_valid())
    {
        return Err(SharedRecordRejection::Malformed);
    }
    if !record.url.is_empty() && !is_syncable_shared_tab_url(&record.url) {
        return Err(SharedRecordRejection::UnsafeUrl);
    }
    if record.closed_stamp.is_none() && record.url.is_empty() {
        return Err(SharedRecordRejection::UnsafeUrl);
    }
    if record
        .favicon_url
        .as_deref()
        .is_some_and(|url| !url.is_empty() && !is_safe_favicon_url(url))
    {
        return Err(SharedRecordRejection::UnsafeUrl);
    }
    if let Some(page_state) = &record.page_state {
        if !page_state.for_url.is_empty() && !is_syncable_shared_tab_url(&page_state.for_url) {
            return Err(SharedRecordRejection::UnsafeUrl);
        }
        if !page_state.scroll_x.is_finite()
            || !page_state.scroll_y.is_finite()
            || !page_state.zoom.is_finite()
            || page_state.zoom <= 0.0
        {
            return Err(SharedRecordRejection::Malformed);
        }
    }
    if record
        .origin_workspace_key
        .as_deref()
        .is_some_and(|key| key.len() > MAX_WORKSPACE_KEY_LEN)
    {
        return Err(SharedRecordRejection::Malformed);
    }
    if record.closed_stamp.is_none() {
        if !is_valid_record_id(&record.space_id) || !is_valid_rank(&record.rank) {
            return Err(SharedRecordRejection::Malformed);
        }
        if record
            .folder_id
            .as_deref()
            .is_some_and(|folder_id| !is_valid_record_id(folder_id))
        {
            return Err(SharedRecordRejection::Malformed);
        }
    }
    Ok(())
}

fn write_canonical_value(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (idx, (key, val)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Ok(key_json) = serde_json::to_string(key) {
                    out.push_str(&key_json);
                }
                out.push(':');
                write_canonical_value(val, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_value(item, out);
            }
            out.push(']');
        }
        other => {
            if let Ok(text) = serde_json::to_string(other) {
                out.push_str(&text);
            }
        }
    }
}

fn canonical_extra_string(extra: &BTreeMap<String, Value>) -> String {
    let mut out = String::new();
    out.push('{');
    for (idx, (key, val)) in extra.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        if let Ok(key_json) = serde_json::to_string(key) {
            out.push_str(&key_json);
        }
        out.push(':');
        write_canonical_value(val, &mut out);
    }
    out.push('}');
    out
}

fn canonical_f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0.0f64.to_bits()
    } else {
        value.to_bits()
    }
}

fn canonical_page_state_key(
    page_state: Option<&TabPageState>,
) -> Option<(u64, u64, u64, String, String)> {
    page_state.map(|ps| {
        (
            canonical_f64_bits(ps.scroll_x),
            canonical_f64_bits(ps.scroll_y),
            canonical_f64_bits(ps.zoom),
            ps.for_url.clone(),
            canonical_extra_string(&ps.extra),
        )
    })
}

fn merge_created_at(a: i64, b: i64) -> i64 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        (x, y) => x.min(y),
    }
}

fn merge_non_empty_min(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        (false, false) => a.min(b).to_string(),
    }
}

fn merge_opt_string_min(a: Option<&str>, b: Option<&str>) -> Option<String> {
    match (a, b) {
        (None, other) | (other, None) => other.map(str::to_string),
        (Some(sa), Some(sb)) => Some(sa.min(sb).to_string()),
    }
}

fn merge_optional_stamp(a: Option<&HlcStamp>, b: Option<&HlcStamp>) -> Option<HlcStamp> {
    match (a, b) {
        (Some(sa), Some(sb)) => Some(if sa >= sb { sa.clone() } else { sb.clone() }),
        (Some(s), None) | (None, Some(s)) => Some(s.clone()),
        (None, None) => None,
    }
}

/// Pure semilattice merge of two [`SharedProfileRecord`] versions for the same `profileId`.
#[must_use]
pub fn merge_profile(
    local: Option<&SharedProfileRecord>,
    remote: &SharedProfileRecord,
) -> SharedProfileRecord {
    let Some(local) = local else {
        let mut out = remote.clone();
        if out.profile_id == DEFAULT_PROFILE_ID {
            out.deleted_stamp = None;
        }
        return out;
    };
    let pick_remote = match remote.updated_stamp.cmp(&local.updated_stamp) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            (
                &remote.name,
                &remote.color,
                &remote.icon,
                &remote.rank,
                canonical_extra_string(&remote.extra),
            ) > (
                &local.name,
                &local.color,
                &local.icon,
                &local.rank,
                canonical_extra_string(&local.extra),
            )
        }
    };
    let winner = if pick_remote { remote } else { local };
    let deleted_stamp = if winner.profile_id == DEFAULT_PROFILE_ID {
        None
    } else {
        merge_optional_stamp(local.deleted_stamp.as_ref(), remote.deleted_stamp.as_ref())
    };
    SharedProfileRecord {
        profile_id: winner.profile_id.clone(),
        name: winner.name.clone(),
        color: winner.color.clone(),
        icon: winner.icon.clone(),
        rank: winner.rank.clone(),
        created_at: merge_created_at(local.created_at, remote.created_at),
        updated_stamp: winner.updated_stamp.clone(),
        deleted_stamp,
        extra: winner.extra.clone(),
    }
}

/// Pure semilattice merge of two [`SharedSpaceRecord`] versions for the same `spaceId`.
#[must_use]
pub fn merge_space(
    local: Option<&SharedSpaceRecord>,
    remote: &SharedSpaceRecord,
) -> SharedSpaceRecord {
    let Some(local) = local else {
        let mut out = remote.clone();
        if out.space_id == DEFAULT_SPACE_ID {
            out.deleted_stamp = None;
        }
        return out;
    };
    let pick_remote = match remote.updated_stamp.cmp(&local.updated_stamp) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            (
                &remote.name,
                &remote.color,
                &remote.icon,
                &remote.profile_id,
                &remote.rank,
                canonical_extra_string(&remote.extra),
            ) > (
                &local.name,
                &local.color,
                &local.icon,
                &local.profile_id,
                &local.rank,
                canonical_extra_string(&local.extra),
            )
        }
    };
    let winner = if pick_remote { remote } else { local };
    let deleted_stamp = if winner.space_id == DEFAULT_SPACE_ID {
        None
    } else {
        merge_optional_stamp(local.deleted_stamp.as_ref(), remote.deleted_stamp.as_ref())
    };
    SharedSpaceRecord {
        space_id: winner.space_id.clone(),
        name: winner.name.clone(),
        color: winner.color.clone(),
        icon: winner.icon.clone(),
        profile_id: winner.profile_id.clone(),
        rank: winner.rank.clone(),
        created_at: merge_created_at(local.created_at, remote.created_at),
        updated_stamp: winner.updated_stamp.clone(),
        deleted_stamp,
        extra: winner.extra.clone(),
    }
}

/// Pure semilattice merge of two [`SharedFolderRecord`] versions for the same `folderId`.
#[must_use]
pub fn merge_folder(
    local: Option<&SharedFolderRecord>,
    remote: &SharedFolderRecord,
) -> SharedFolderRecord {
    let Some(local) = local else {
        return remote.clone();
    };
    let pick_remote = match remote.updated_stamp.cmp(&local.updated_stamp) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            (
                &remote.space_id,
                &remote.name,
                &remote.parent_id,
                &remote.rank,
                canonical_extra_string(&remote.extra),
            ) > (
                &local.space_id,
                &local.name,
                &local.parent_id,
                &local.rank,
                canonical_extra_string(&local.extra),
            )
        }
    };
    let winner = if pick_remote { remote } else { local };
    SharedFolderRecord {
        folder_id: winner.folder_id.clone(),
        space_id: winner.space_id.clone(),
        name: winner.name.clone(),
        parent_id: winner.parent_id.clone(),
        rank: winner.rank.clone(),
        created_at: merge_created_at(local.created_at, remote.created_at),
        updated_stamp: winner.updated_stamp.clone(),
        deleted_stamp: merge_optional_stamp(
            local.deleted_stamp.as_ref(),
            remote.deleted_stamp.as_ref(),
        ),
        extra: winner.extra.clone(),
    }
}

/// Pure semilattice merge of two [`SharedTabRecord`] versions for the same `tabId`.
///
/// Placement (`spaceId`, `profileId`, `section`, `folderId`, `rank`) and content (`url`, `title`,
/// `faviconUrl`, `engineHint`, `pageState`, `extra`) are merged independently using their own HLC
/// stamps. `closedStamp` is a final tombstone that beats any placement or content stamp.
#[must_use]
pub fn merge_tab(local: Option<&SharedTabRecord>, remote: &SharedTabRecord) -> SharedTabRecord {
    let Some(local) = local else {
        return remote.clone();
    };

    let pick_remote_placement = match remote.placement_stamp.cmp(&local.placement_stamp) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            (
                &remote.space_id,
                &remote.profile_id,
                remote.section,
                &remote.folder_id,
                &remote.rank,
            ) > (
                &local.space_id,
                &local.profile_id,
                local.section,
                &local.folder_id,
                &local.rank,
            )
        }
    };
    let placement = if pick_remote_placement { remote } else { local };

    let pick_remote_content = match remote.content_stamp.cmp(&local.content_stamp) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            (
                &remote.url,
                &remote.title,
                &remote.favicon_url,
                &remote.engine_hint,
                canonical_page_state_key(remote.page_state.as_ref()),
                canonical_extra_string(&remote.extra),
            ) > (
                &local.url,
                &local.title,
                &local.favicon_url,
                &local.engine_hint,
                canonical_page_state_key(local.page_state.as_ref()),
                canonical_extra_string(&local.extra),
            )
        }
    };
    let content = if pick_remote_content { remote } else { local };

    SharedTabRecord {
        tab_id: local.tab_id.clone(),
        space_id: placement.space_id.clone(),
        profile_id: placement.profile_id.clone(),
        section: placement.section,
        folder_id: placement.folder_id.clone(),
        rank: placement.rank.clone(),
        url: content.url.clone(),
        title: content.title.clone(),
        favicon_url: content.favicon_url.clone(),
        engine_hint: content.engine_hint.clone(),
        origin_machine_id: merge_non_empty_min(&local.origin_machine_id, &remote.origin_machine_id),
        origin_workspace_key: merge_opt_string_min(
            local.origin_workspace_key.as_deref(),
            remote.origin_workspace_key.as_deref(),
        ),
        created_at: merge_created_at(local.created_at, remote.created_at),
        placement_stamp: placement.placement_stamp.clone(),
        content_stamp: content.content_stamp.clone(),
        closed_stamp: merge_optional_stamp(
            local.closed_stamp.as_ref(),
            remote.closed_stamp.as_ref(),
        ),
        page_state: content.page_state.clone(),
        extra: content.extra.clone(),
    }
}

/// Validates and merges a batch of remote shared records into `state`.
///
/// Invalid records (for example `javascript:` or `file://` URLs, private tabs, or attempts to
/// delete `"default"` / `"space-default"`) are skipped and counted in the returned
/// [`SharedMergeStats`]. When `clock` is provided, every accepted record's stamps advance the
/// local HLC capped at `now_ms + MAX_CLOCK_DRIFT_MS`.
pub fn merge_shared_batch(
    state: &mut SharedBrowserState,
    mut clock: Option<&mut HlcClock>,
    batch: &SharedSyncBatch,
    now_ms: i64,
) -> SharedMergeStats {
    let mut stats = SharedMergeStats::default();

    for remote in &batch.profiles {
        if let Err(rejection) = validate_profile(remote) {
            stats.record_rejection(rejection);
            continue;
        }
        if let Some(hlc) = clock.as_deref_mut() {
            hlc.receive(&remote.updated_stamp, now_ms);
            if let Some(deleted) = &remote.deleted_stamp {
                hlc.receive(deleted, now_ms);
            }
        }
        let merged = merge_profile(state.profiles.get(&remote.profile_id), remote);
        if state.profiles.get(&remote.profile_id) != Some(&merged) {
            state.profiles.insert(merged.profile_id.clone(), merged);
            stats.applied_profiles += 1;
        }
    }

    for remote in &batch.spaces {
        if let Err(rejection) = validate_space(remote) {
            stats.record_rejection(rejection);
            continue;
        }
        if let Some(hlc) = clock.as_deref_mut() {
            hlc.receive(&remote.updated_stamp, now_ms);
            if let Some(deleted) = &remote.deleted_stamp {
                hlc.receive(deleted, now_ms);
            }
        }
        let merged = merge_space(state.spaces.get(&remote.space_id), remote);
        if state.spaces.get(&remote.space_id) != Some(&merged) {
            state.spaces.insert(merged.space_id.clone(), merged);
            stats.applied_spaces += 1;
        }
    }

    for remote in &batch.folders {
        if let Err(rejection) = validate_folder(remote) {
            stats.record_rejection(rejection);
            continue;
        }
        if let Some(hlc) = clock.as_deref_mut() {
            hlc.receive(&remote.updated_stamp, now_ms);
            if let Some(deleted) = &remote.deleted_stamp {
                hlc.receive(deleted, now_ms);
            }
        }
        let merged = merge_folder(state.folders.get(&remote.folder_id), remote);
        if state.folders.get(&remote.folder_id) != Some(&merged) {
            state.folders.insert(merged.folder_id.clone(), merged);
            stats.applied_folders += 1;
        }
    }

    for remote in &batch.tabs {
        if let Err(rejection) = validate_tab(remote) {
            stats.record_rejection(rejection);
            continue;
        }
        if let Some(hlc) = clock.as_deref_mut() {
            hlc.receive(&remote.placement_stamp, now_ms);
            hlc.receive(&remote.content_stamp, now_ms);
            if let Some(closed) = &remote.closed_stamp {
                hlc.receive(closed, now_ms);
            }
        }
        let merged = merge_tab(state.tabs.get(&remote.tab_id), remote);
        if state.tabs.get(&remote.tab_id) != Some(&merged) {
            state.tabs.insert(merged.tab_id.clone(), merged);
            stats.applied_tabs += 1;
        }
    }

    stats
}

/// Pure merge of two full [`SharedBrowserState`] snapshots.
#[must_use]
pub fn merge_shared_states(
    local: &SharedBrowserState,
    remote: &SharedBrowserState,
) -> (SharedBrowserState, SharedMergeStats) {
    let mut out = local.clone();
    let batch = SharedSyncBatch {
        profiles: remote.profiles.values().cloned().collect(),
        spaces: remote.spaces.values().cloned().collect(),
        folders: remote.folders.values().cloned().collect(),
        tabs: remote.tabs.values().cloned().collect(),
    };
    let stats = merge_shared_batch(&mut out, None, &batch, 0);
    (out, stats)
}

/// Read-only projected profile (unstamped view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedProfile {
    pub profile_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub rank: String,
    pub created_at: i64,
}

/// Read-only projected Space (unstamped view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedSpace {
    pub space_id: String,
    pub name: String,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub profile_id: String,
    pub rank: String,
    pub created_at: i64,
}

/// Read-only projected Folder (unstamped view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedFolder {
    pub folder_id: String,
    pub space_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub rank: String,
    pub created_at: i64,
}

/// Read-only projected Tab (unstamped view). Stamps are mirrored verbatim from the raw record
/// and are never mutated by read-time repairs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedTab {
    pub tab_id: String,
    pub space_id: String,
    pub profile_id: String,
    pub section: SharedTabSection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    pub rank: String,
    pub url: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_hint: Option<String>,
    pub origin_machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_workspace_key: Option<String>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_state: Option<TabPageState>,
    pub placement_stamp: HlcStamp,
    pub content_stamp: HlcStamp,
}

/// Deterministic read-only projection of a [`SharedBrowserState`].
///
/// Every device computes the exact same repaired sidebar view without writing any repair edits
/// back into the CRDT state:
/// * Profile `"default"` and Space `"space-default"` always exist.
/// * Spaces and tabs referencing a deleted/missing profile read as profile `"default"`.
/// * Folders and tabs of a deleted/missing Space project to the first remaining Space by
///   `(rank, spaceId)`.
/// * Folder parents that are deleted, missing, cross-space, or part of any parent cycle read as
///   top level (`parent_id: None`).
/// * At most [`MAX_FAVORITES`] (12) tabs globally remain in `favorite` (ordered by
///   `(rank, tabId)`); any overflow projects to `pinned`.
/// * Tabs whose folder is deleted, missing, cross-space, or whose projected section is not
///   `pinned` project with `folder_id: None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedBrowserView {
    pub profiles: Vec<ProjectedProfile>,
    pub spaces: Vec<ProjectedSpace>,
    pub folders: Vec<ProjectedFolder>,
    pub tabs: Vec<ProjectedTab>,
}

/// Computes the deterministic, unstamped read projection of `state`.
#[must_use]
pub fn project_shared_browser(state: &SharedBrowserState) -> ProjectedBrowserView {
    // 1. Live profiles, guaranteeing built-in `"default"` always exists.
    let mut profiles: Vec<ProjectedProfile> = state
        .profiles
        .values()
        .filter(|profile| !profile.is_deleted() && !is_private_profile(&profile.profile_id))
        .map(|profile| {
            let name = if profile.profile_id == DEFAULT_PROFILE_ID && profile.name.trim().is_empty()
            {
                DEFAULT_PROFILE_NAME.to_string()
            } else {
                profile.name.clone()
            };
            ProjectedProfile {
                profile_id: profile.profile_id.clone(),
                name,
                color: profile.color.clone(),
                icon: profile.icon.clone(),
                rank: profile.rank.clone(),
                created_at: profile.created_at,
            }
        })
        .collect();
    if !profiles
        .iter()
        .any(|profile| profile.profile_id == DEFAULT_PROFILE_ID)
    {
        profiles.push(ProjectedProfile {
            profile_id: DEFAULT_PROFILE_ID.to_string(),
            name: DEFAULT_PROFILE_NAME.to_string(),
            color: None,
            icon: None,
            rank: String::new(),
            created_at: 0,
        });
    }
    profiles.sort_by(|a, b| {
        (a.profile_id != DEFAULT_PROFILE_ID)
            .cmp(&(b.profile_id != DEFAULT_PROFILE_ID))
            .then_with(|| cmp_rank_and_id(&a.rank, &a.profile_id, &b.rank, &b.profile_id))
    });
    let live_profile_ids: BTreeSet<&str> = profiles
        .iter()
        .map(|profile| profile.profile_id.as_str())
        .collect();

    // 2. Live spaces, guaranteeing `"space-default"` always exists; deleted profiles fall back to
    //    `"default"`.
    let mut spaces: Vec<ProjectedSpace> = state
        .spaces
        .values()
        .filter(|space| !space.is_deleted() && !is_private_profile(&space.profile_id))
        .map(|space| {
            let name = if space.space_id == DEFAULT_SPACE_ID && space.name.trim().is_empty() {
                DEFAULT_SPACE_NAME.to_string()
            } else {
                space.name.clone()
            };
            let color = if space.space_id == DEFAULT_SPACE_ID && space.color.trim().is_empty() {
                DEFAULT_SPACE_COLOR.to_string()
            } else {
                space.color.clone()
            };
            let profile_id = if live_profile_ids.contains(space.profile_id.as_str()) {
                space.profile_id.clone()
            } else {
                DEFAULT_PROFILE_ID.to_string()
            };
            ProjectedSpace {
                space_id: space.space_id.clone(),
                name,
                color,
                icon: space.icon.clone(),
                profile_id,
                rank: space.rank.clone(),
                created_at: space.created_at,
            }
        })
        .collect();
    if !spaces
        .iter()
        .any(|space| space.space_id == DEFAULT_SPACE_ID)
    {
        spaces.push(ProjectedSpace {
            space_id: DEFAULT_SPACE_ID.to_string(),
            name: DEFAULT_SPACE_NAME.to_string(),
            color: DEFAULT_SPACE_COLOR.to_string(),
            icon: None,
            profile_id: DEFAULT_PROFILE_ID.to_string(),
            rank: rank_initial(),
            created_at: 0,
        });
    }
    spaces.sort_by(|a, b| cmp_rank_and_id(&a.rank, &a.space_id, &b.rank, &b.space_id));
    let first_space_id = spaces[0].space_id.clone();
    let live_space_ids: BTreeSet<&str> =
        spaces.iter().map(|space| space.space_id.as_str()).collect();

    // 3. Live folders: deleted spaces move to `first_space_id`; missing, cross-space, or cyclic
    //    folder parents read as top level (`parent_id: None`).
    let mut raw_folders: BTreeMap<String, ProjectedFolder> = BTreeMap::new();
    for folder in state.folders.values().filter(|folder| !folder.is_deleted()) {
        let space_id = if live_space_ids.contains(folder.space_id.as_str()) {
            folder.space_id.clone()
        } else {
            first_space_id.clone()
        };
        raw_folders.insert(
            folder.folder_id.clone(),
            ProjectedFolder {
                folder_id: folder.folder_id.clone(),
                space_id,
                name: folder.name.clone(),
                parent_id: folder.parent_id.clone(),
                rank: folder.rank.clone(),
                created_at: folder.created_at,
            },
        );
    }

    // Clear missing, self, and cross-space parents first.
    let initial_parents: BTreeMap<String, Option<String>> = raw_folders
        .iter()
        .map(|(id, folder)| {
            let valid_parent = folder.parent_id.as_ref().and_then(|parent_id| {
                if parent_id == id {
                    return None;
                }
                let parent = raw_folders.get(parent_id)?;
                if parent.space_id != folder.space_id {
                    return None;
                }
                Some(parent_id.clone())
            });
            (id.clone(), valid_parent)
        })
        .collect();

    // Every folder that lies on a parent cycle reads as top level.
    let mut cycle_nodes: BTreeSet<String> = BTreeSet::new();
    for start in initial_parents.keys() {
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut current = initial_parents
            .get(start)
            .and_then(|parent| parent.as_deref());
        while let Some(next) = current {
            if next == start.as_str() {
                cycle_nodes.insert(start.clone());
                break;
            }
            if !visited.insert(next) {
                break;
            }
            current = initial_parents
                .get(next)
                .and_then(|parent| parent.as_deref());
        }
    }

    let mut folders: Vec<ProjectedFolder> = raw_folders
        .into_values()
        .map(|mut folder| {
            folder.parent_id = if cycle_nodes.contains(&folder.folder_id) {
                None
            } else {
                initial_parents.get(&folder.folder_id).cloned().flatten()
            };
            folder
        })
        .collect();
    folders.sort_by(|a, b| {
        a.space_id
            .cmp(&b.space_id)
            .then_with(|| a.parent_id.cmp(&b.parent_id))
            .then_with(|| cmp_rank_and_id(&a.rank, &a.folder_id, &b.rank, &b.folder_id))
    });
    let live_folder_spaces: BTreeMap<&str, &str> = folders
        .iter()
        .map(|folder| (folder.folder_id.as_str(), folder.space_id.as_str()))
        .collect();

    // 4. Live tabs: global MAX_FAVORITES=12 overflow by `(rank, tabId)` -> `pinned`; deleted space
    //    -> first remaining space; deleted profile -> `default`; deleted/invalid folder -> `None`.
    let live_tabs: Vec<&SharedTabRecord> = state
        .tabs
        .values()
        .filter(|tab| !tab.is_closed() && !is_private_profile(&tab.profile_id))
        .collect();

    let mut favorite_tabs: Vec<&SharedTabRecord> = live_tabs
        .iter()
        .copied()
        .filter(|tab| tab.section == SharedTabSection::Favorite)
        .collect();
    favorite_tabs.sort_by(|a, b| cmp_rank_and_id(&a.rank, &a.tab_id, &b.rank, &b.tab_id));
    let overflowed_favorites: BTreeSet<&str> = favorite_tabs
        .into_iter()
        .skip(MAX_FAVORITES)
        .map(|tab| tab.tab_id.as_str())
        .collect();

    let mut tabs: Vec<ProjectedTab> = live_tabs
        .into_iter()
        .map(|tab| {
            let space_id = if live_space_ids.contains(tab.space_id.as_str()) {
                tab.space_id.clone()
            } else {
                first_space_id.clone()
            };
            let profile_id = if live_profile_ids.contains(tab.profile_id.as_str()) {
                tab.profile_id.clone()
            } else {
                DEFAULT_PROFILE_ID.to_string()
            };
            let section = if overflowed_favorites.contains(tab.tab_id.as_str()) {
                SharedTabSection::Pinned
            } else {
                tab.section
            };
            let folder_id = if section == SharedTabSection::Pinned {
                tab.folder_id.as_ref().and_then(|fid| {
                    if live_folder_spaces.get(fid.as_str()) == Some(&space_id.as_str()) {
                        Some(fid.clone())
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            ProjectedTab {
                tab_id: tab.tab_id.clone(),
                space_id,
                profile_id,
                section,
                folder_id,
                rank: tab.rank.clone(),
                url: tab.url.clone(),
                title: tab.title.clone(),
                favicon_url: tab.favicon_url.clone(),
                engine_hint: tab.engine_hint.clone(),
                origin_machine_id: tab.origin_machine_id.clone(),
                origin_workspace_key: tab.origin_workspace_key.clone(),
                created_at: tab.created_at,
                page_state: tab.page_state.clone(),
                placement_stamp: tab.placement_stamp.clone(),
                content_stamp: tab.content_stamp.clone(),
            }
        })
        .collect();
    tabs.sort_by(|a, b| {
        a.space_id
            .cmp(&b.space_id)
            .then_with(|| a.section.cmp(&b.section))
            .then_with(|| a.folder_id.cmp(&b.folder_id))
            .then_with(|| cmp_rank_and_id(&a.rank, &a.tab_id, &b.rank, &b.tab_id))
    });

    ProjectedBrowserView {
        profiles,
        spaces,
        folders,
        tabs,
    }
}

/// Whether a tombstone stamp has exceeded the 180-day [`SHARED_TOMBSTONE_TTL_MS`] retention window.
#[must_use]
pub fn is_tombstone_expired(stamp: &HlcStamp, now_ms: i64) -> bool {
    now_ms.saturating_sub(stamp.wall_ms) > SHARED_TOMBSTONE_TTL_MS
}

/// Removes tombstones older than [`SHARED_TOMBSTONE_TTL_MS`] (180 days) from `state`.
/// Returns how many tombstones were pruned.
pub fn prune_expired_tombstones(state: &mut SharedBrowserState, now_ms: i64) -> usize {
    let mut pruned = 0;
    state.profiles.retain(|_, record| {
        let drop = record
            .tombstone_stamp()
            .is_some_and(|stamp| is_tombstone_expired(stamp, now_ms));
        if drop {
            pruned += 1;
        }
        !drop
    });
    state.spaces.retain(|_, record| {
        let drop = record
            .tombstone_stamp()
            .is_some_and(|stamp| is_tombstone_expired(stamp, now_ms));
        if drop {
            pruned += 1;
        }
        !drop
    });
    state.folders.retain(|_, record| {
        let drop = record
            .tombstone_stamp()
            .is_some_and(|stamp| is_tombstone_expired(stamp, now_ms));
        if drop {
            pruned += 1;
        }
        !drop
    });
    state.tabs.retain(|_, record| {
        let drop = record
            .tombstone_stamp()
            .is_some_and(|stamp| is_tombstone_expired(stamp, now_ms));
        if drop {
            pruned += 1;
        }
        !drop
    });
    pruned
}

/// Whether a device has been offline longer than [`OFFLINE_FULL_PULL_THRESHOLD_MS`] (180 days)
/// and must perform a full pull while sending only objects it locally edited since `last_sync_at`.
#[must_use]
pub fn needs_full_pull_after_offline(last_sync_at: Option<i64>, now_ms: i64) -> bool {
    last_sync_at.is_some_and(|last| now_ms.saturating_sub(last) > OFFLINE_FULL_PULL_THRESHOLD_MS)
}

fn edited_locally_since(stamp: &HlcStamp, local_device_id: &str, last_sync_at: i64) -> bool {
    stamp.device_id == local_device_id && stamp.wall_ms > last_sync_at
}

/// Extracts only the shared records edited locally by `local_device_id` after `last_sync_at`.
#[must_use]
pub fn select_local_edits_since(
    state: &SharedBrowserState,
    local_device_id: &str,
    last_sync_at: i64,
) -> SharedSyncBatch {
    let profiles = state
        .profiles
        .values()
        .filter(|record| {
            edited_locally_since(&record.updated_stamp, local_device_id, last_sync_at)
                || record
                    .deleted_stamp
                    .as_ref()
                    .is_some_and(|s| edited_locally_since(s, local_device_id, last_sync_at))
        })
        .cloned()
        .collect();
    let spaces = state
        .spaces
        .values()
        .filter(|record| {
            edited_locally_since(&record.updated_stamp, local_device_id, last_sync_at)
                || record
                    .deleted_stamp
                    .as_ref()
                    .is_some_and(|s| edited_locally_since(s, local_device_id, last_sync_at))
        })
        .cloned()
        .collect();
    let folders = state
        .folders
        .values()
        .filter(|record| {
            edited_locally_since(&record.updated_stamp, local_device_id, last_sync_at)
                || record
                    .deleted_stamp
                    .as_ref()
                    .is_some_and(|s| edited_locally_since(s, local_device_id, last_sync_at))
        })
        .cloned()
        .collect();
    let tabs = state
        .tabs
        .values()
        .filter(|record| {
            edited_locally_since(&record.placement_stamp, local_device_id, last_sync_at)
                || edited_locally_since(&record.content_stamp, local_device_id, last_sync_at)
                || record
                    .closed_stamp
                    .as_ref()
                    .is_some_and(|s| edited_locally_since(s, local_device_id, last_sync_at))
        })
        .cloned()
        .collect();
    SharedSyncBatch {
        profiles,
        spaces,
        folders,
        tabs,
    }
}

/// Reconciles local state after a full pull when the device has been offline for more than 180
/// days: starts from the full remote pull, merges only objects this device edited since
/// `last_sync_at`, and returns `(reconciled_state, outbound_edits_to_send, remote_merge_stats)`.
///
/// Unedited local records that are absent from `full_pull_remote` (because their tombstone
/// expired while this device was offline) are dropped rather than resurrected.
#[must_use]
pub fn reconcile_after_stale_offline_pull(
    local: &SharedBrowserState,
    full_pull_remote: &SharedBrowserState,
    local_device_id: &str,
    last_sync_at: i64,
) -> (SharedBrowserState, SharedSyncBatch, SharedMergeStats) {
    let mut reconciled = SharedBrowserState::default();
    let remote_batch = SharedSyncBatch {
        profiles: full_pull_remote.profiles.values().cloned().collect(),
        spaces: full_pull_remote.spaces.values().cloned().collect(),
        folders: full_pull_remote.folders.values().cloned().collect(),
        tabs: full_pull_remote.tabs.values().cloned().collect(),
    };
    let stats = merge_shared_batch(&mut reconciled, None, &remote_batch, 0);

    let local_edits = select_local_edits_since(local, local_device_id, last_sync_at);
    let _ = merge_shared_batch(&mut reconciled, None, &local_edits, 0);

    let outbound = SharedSyncBatch {
        profiles: local_edits
            .profiles
            .iter()
            .filter_map(|edit| {
                let merged = reconciled.profiles.get(&edit.profile_id)?;
                if full_pull_remote.profiles.get(&edit.profile_id) != Some(merged) {
                    Some(merged.clone())
                } else {
                    None
                }
            })
            .collect(),
        spaces: local_edits
            .spaces
            .iter()
            .filter_map(|edit| {
                let merged = reconciled.spaces.get(&edit.space_id)?;
                if full_pull_remote.spaces.get(&edit.space_id) != Some(merged) {
                    Some(merged.clone())
                } else {
                    None
                }
            })
            .collect(),
        folders: local_edits
            .folders
            .iter()
            .filter_map(|edit| {
                let merged = reconciled.folders.get(&edit.folder_id)?;
                if full_pull_remote.folders.get(&edit.folder_id) != Some(merged) {
                    Some(merged.clone())
                } else {
                    None
                }
            })
            .collect(),
        tabs: local_edits
            .tabs
            .iter()
            .filter_map(|edit| {
                let merged = reconciled.tabs.get(&edit.tab_id)?;
                if full_pull_remote.tabs.get(&edit.tab_id) != Some(merged) {
                    Some(merged.clone())
                } else {
                    None
                }
            })
            .collect(),
    };

    (reconciled, outbound, stats)
}

/// Parameters for creating a new shared tab locally.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSharedTab {
    pub tab_id: String,
    pub space_id: String,
    pub profile_id: String,
    pub section: SharedTabSection,
    pub folder_id: Option<String>,
    pub rank: String,
    pub url: String,
    pub title: String,
    pub favicon_url: Option<String>,
    pub engine_hint: Option<String>,
    pub origin_machine_id: String,
    pub origin_workspace_key: Option<String>,
    pub page_state: Option<TabPageState>,
}

/// Creates a new shared profile stamped with `clock`.
///
/// # Errors
/// Returns [`SharedMutationError`] on invalid id, private profile, empty name, or invalid rank.
#[allow(clippy::too_many_arguments)]
pub fn create_profile(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    profile_id: impl Into<String>,
    name: impl Into<String>,
    color: Option<String>,
    icon: Option<String>,
    rank: impl Into<String>,
) -> Result<SharedProfileRecord, SharedMutationError> {
    let profile_id = profile_id.into();
    let name = name.into();
    let rank = rank.into();
    if !is_valid_record_id(&profile_id) {
        return Err(SharedMutationError::InvalidId);
    }
    if is_private_profile(&profile_id) {
        return Err(SharedMutationError::PrivateNotSyncable);
    }
    if name.trim().is_empty() {
        return Err(SharedMutationError::InvalidName);
    }
    if !rank.is_empty() && !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing_stamp = state
        .profiles
        .get(&profile_id)
        .map(|existing| &existing.updated_stamp);
    let stamp = clock.tick_above(now_ms, existing_stamp);
    let record = SharedProfileRecord {
        profile_id: profile_id.clone(),
        name,
        color,
        icon,
        rank,
        created_at: now_ms,
        updated_stamp: stamp,
        deleted_stamp: None,
        extra: BTreeMap::new(),
    };
    state.profiles.insert(profile_id, record.clone());
    Ok(record)
}

/// Updates an existing shared profile, stamping strictly above both `clock` and the profile's
/// current stamp while preserving unknown fields in `extra`.
///
/// # Errors
/// Returns [`SharedMutationError`] if the profile does not exist, is deleted, or inputs are invalid.
#[allow(clippy::too_many_arguments)]
pub fn update_profile(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    profile_id: &str,
    name: impl Into<String>,
    color: Option<String>,
    icon: Option<String>,
    rank: impl Into<String>,
) -> Result<SharedProfileRecord, SharedMutationError> {
    let name = name.into();
    let rank = rank.into();
    if name.trim().is_empty() {
        return Err(SharedMutationError::InvalidName);
    }
    if !rank.is_empty() && !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing = state
        .profiles
        .get(profile_id)
        .ok_or(SharedMutationError::NotFound)?;
    if existing.is_deleted() {
        return Err(SharedMutationError::NotFound);
    }
    let stamp = clock.tick_above(now_ms, Some(&existing.updated_stamp));
    let updated = SharedProfileRecord {
        name,
        color,
        icon,
        rank,
        updated_stamp: stamp,
        ..existing.clone()
    };
    state
        .profiles
        .insert(updated.profile_id.clone(), updated.clone());
    Ok(updated)
}

/// Tombstones a shared profile. Profile `"default"` cannot be deleted.
///
/// # Errors
/// Returns [`SharedMutationError::ProtectedRecord`] for `"default"`, or
/// [`SharedMutationError::NotFound`] if the profile does not exist.
pub fn delete_profile(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    profile_id: &str,
) -> Result<SharedProfileRecord, SharedMutationError> {
    if profile_id == DEFAULT_PROFILE_ID {
        return Err(SharedMutationError::ProtectedRecord(DEFAULT_PROFILE_ID));
    }
    let existing = state
        .profiles
        .get(profile_id)
        .ok_or(SharedMutationError::NotFound)?;
    let floor = existing
        .deleted_stamp
        .as_ref()
        .map_or(&existing.updated_stamp, |deleted| {
            std::cmp::max(deleted, &existing.updated_stamp)
        });
    let stamp = clock.tick_above(now_ms, Some(floor));
    let deleted = SharedProfileRecord {
        deleted_stamp: Some(stamp),
        ..existing.clone()
    };
    state
        .profiles
        .insert(deleted.profile_id.clone(), deleted.clone());
    Ok(deleted)
}

/// Creates a new shared Space stamped with `clock`.
///
/// # Errors
/// Returns [`SharedMutationError`] on invalid id, private profile, empty name, or invalid rank.
#[allow(clippy::too_many_arguments)]
pub fn create_space(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    space_id: impl Into<String>,
    name: impl Into<String>,
    color: impl Into<String>,
    icon: Option<String>,
    profile_id: impl Into<String>,
    rank: impl Into<String>,
) -> Result<SharedSpaceRecord, SharedMutationError> {
    let space_id = space_id.into();
    let name = name.into();
    let color = color.into();
    let profile_id = profile_id.into();
    let rank = rank.into();
    if !is_valid_record_id(&space_id) {
        return Err(SharedMutationError::InvalidId);
    }
    if is_private_profile(&profile_id) {
        return Err(SharedMutationError::PrivateNotSyncable);
    }
    if name.trim().is_empty() {
        return Err(SharedMutationError::InvalidName);
    }
    if !rank.is_empty() && !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing_stamp = state
        .spaces
        .get(&space_id)
        .map(|existing| &existing.updated_stamp);
    let stamp = clock.tick_above(now_ms, existing_stamp);
    let record = SharedSpaceRecord {
        space_id: space_id.clone(),
        name,
        color,
        icon,
        profile_id,
        rank,
        created_at: now_ms,
        updated_stamp: stamp,
        deleted_stamp: None,
        extra: BTreeMap::new(),
    };
    state.spaces.insert(space_id, record.clone());
    Ok(record)
}

/// Updates an existing shared Space, preserving `extra` and stamping above the current stamp.
///
/// # Errors
/// Returns [`SharedMutationError`] if not found, deleted, private profile, empty name, or invalid
/// rank.
#[allow(clippy::too_many_arguments)]
pub fn update_space(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    space_id: &str,
    name: impl Into<String>,
    color: impl Into<String>,
    icon: Option<String>,
    profile_id: impl Into<String>,
    rank: impl Into<String>,
) -> Result<SharedSpaceRecord, SharedMutationError> {
    let name = name.into();
    let color = color.into();
    let profile_id = profile_id.into();
    let rank = rank.into();
    if is_private_profile(&profile_id) {
        return Err(SharedMutationError::PrivateNotSyncable);
    }
    if name.trim().is_empty() {
        return Err(SharedMutationError::InvalidName);
    }
    if !rank.is_empty() && !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing = state
        .spaces
        .get(space_id)
        .ok_or(SharedMutationError::NotFound)?;
    if existing.is_deleted() {
        return Err(SharedMutationError::NotFound);
    }
    let stamp = clock.tick_above(now_ms, Some(&existing.updated_stamp));
    let updated = SharedSpaceRecord {
        name,
        color,
        icon,
        profile_id,
        rank,
        updated_stamp: stamp,
        ..existing.clone()
    };
    state
        .spaces
        .insert(updated.space_id.clone(), updated.clone());
    Ok(updated)
}

/// Tombstones a shared Space. Space `"space-default"` cannot be deleted.
///
/// # Errors
/// Returns [`SharedMutationError::ProtectedRecord`] for `"space-default"`, or
/// [`SharedMutationError::NotFound`] if the space does not exist.
pub fn delete_space(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    space_id: &str,
) -> Result<SharedSpaceRecord, SharedMutationError> {
    if space_id == DEFAULT_SPACE_ID {
        return Err(SharedMutationError::ProtectedRecord(DEFAULT_SPACE_ID));
    }
    let existing = state
        .spaces
        .get(space_id)
        .ok_or(SharedMutationError::NotFound)?;
    let floor = existing
        .deleted_stamp
        .as_ref()
        .map_or(&existing.updated_stamp, |deleted| {
            std::cmp::max(deleted, &existing.updated_stamp)
        });
    let stamp = clock.tick_above(now_ms, Some(floor));
    let deleted = SharedSpaceRecord {
        deleted_stamp: Some(stamp),
        ..existing.clone()
    };
    state
        .spaces
        .insert(deleted.space_id.clone(), deleted.clone());
    Ok(deleted)
}

/// Creates a new shared folder stamped with `clock`.
///
/// # Errors
/// Returns [`SharedMutationError`] on invalid ids, empty name, or invalid rank.
#[allow(clippy::too_many_arguments)]
pub fn create_folder(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    folder_id: impl Into<String>,
    space_id: impl Into<String>,
    name: impl Into<String>,
    parent_id: Option<String>,
    rank: impl Into<String>,
) -> Result<SharedFolderRecord, SharedMutationError> {
    let folder_id = folder_id.into();
    let space_id = space_id.into();
    let name = name.into();
    let rank = rank.into();
    if !is_valid_record_id(&folder_id) || !is_valid_record_id(&space_id) {
        return Err(SharedMutationError::InvalidId);
    }
    if parent_id
        .as_deref()
        .is_some_and(|pid| !is_valid_record_id(pid))
    {
        return Err(SharedMutationError::InvalidId);
    }
    if name.trim().is_empty() {
        return Err(SharedMutationError::InvalidName);
    }
    if !rank.is_empty() && !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing_stamp = state
        .folders
        .get(&folder_id)
        .map(|existing| &existing.updated_stamp);
    let stamp = clock.tick_above(now_ms, existing_stamp);
    let record = SharedFolderRecord {
        folder_id: folder_id.clone(),
        space_id,
        name,
        parent_id,
        rank,
        created_at: now_ms,
        updated_stamp: stamp,
        deleted_stamp: None,
        extra: BTreeMap::new(),
    };
    state.folders.insert(folder_id, record.clone());
    Ok(record)
}

/// Updates an existing shared folder, preserving `extra` and stamping above the current stamp.
///
/// # Errors
/// Returns [`SharedMutationError`] if not found, deleted, or inputs are invalid.
#[allow(clippy::too_many_arguments)]
pub fn update_folder(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    folder_id: &str,
    space_id: impl Into<String>,
    name: impl Into<String>,
    parent_id: Option<String>,
    rank: impl Into<String>,
) -> Result<SharedFolderRecord, SharedMutationError> {
    let space_id = space_id.into();
    let name = name.into();
    let rank = rank.into();
    if !is_valid_record_id(&space_id) {
        return Err(SharedMutationError::InvalidId);
    }
    if parent_id
        .as_deref()
        .is_some_and(|pid| !is_valid_record_id(pid))
    {
        return Err(SharedMutationError::InvalidId);
    }
    if name.trim().is_empty() {
        return Err(SharedMutationError::InvalidName);
    }
    if !rank.is_empty() && !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing = state
        .folders
        .get(folder_id)
        .ok_or(SharedMutationError::NotFound)?;
    if existing.is_deleted() {
        return Err(SharedMutationError::NotFound);
    }
    let stamp = clock.tick_above(now_ms, Some(&existing.updated_stamp));
    let updated = SharedFolderRecord {
        space_id,
        name,
        parent_id,
        rank,
        updated_stamp: stamp,
        ..existing.clone()
    };
    state
        .folders
        .insert(updated.folder_id.clone(), updated.clone());
    Ok(updated)
}

/// Tombstones a shared folder. Tabs inside it project with `folder_id: None` on read without
/// rewriting tab stamps.
///
/// # Errors
/// Returns [`SharedMutationError::NotFound`] if the folder does not exist.
pub fn delete_folder(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    folder_id: &str,
) -> Result<SharedFolderRecord, SharedMutationError> {
    let existing = state
        .folders
        .get(folder_id)
        .ok_or(SharedMutationError::NotFound)?;
    let floor = existing
        .deleted_stamp
        .as_ref()
        .map_or(&existing.updated_stamp, |deleted| {
            std::cmp::max(deleted, &existing.updated_stamp)
        });
    let stamp = clock.tick_above(now_ms, Some(floor));
    let deleted = SharedFolderRecord {
        deleted_stamp: Some(stamp),
        ..existing.clone()
    };
    state
        .folders
        .insert(deleted.folder_id.clone(), deleted.clone());
    Ok(deleted)
}

/// Creates a new shared tab locally, stamping both placement and content registers with `clock`.
///
/// # Errors
/// Returns [`SharedMutationError`] on private profile, unsafe URL, or malformed id/rank.
pub fn create_tab(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    input: NewSharedTab,
) -> Result<SharedTabRecord, SharedMutationError> {
    if !is_valid_record_id(&input.tab_id) || !is_valid_record_id(&input.space_id) {
        return Err(SharedMutationError::InvalidId);
    }
    if is_private_profile(&input.profile_id) {
        return Err(SharedMutationError::PrivateNotSyncable);
    }
    if !is_syncable_shared_tab_url(&input.url) {
        return Err(SharedMutationError::UnsafeUrl);
    }
    if input
        .favicon_url
        .as_deref()
        .is_some_and(|url| !url.is_empty() && !is_safe_favicon_url(url))
    {
        return Err(SharedMutationError::UnsafeUrl);
    }
    if input
        .folder_id
        .as_deref()
        .is_some_and(|fid| !is_valid_record_id(fid))
    {
        return Err(SharedMutationError::InvalidId);
    }
    if let Some(ps) = &input.page_state {
        if !ps.for_url.is_empty() && !is_syncable_shared_tab_url(&ps.for_url) {
            return Err(SharedMutationError::UnsafeUrl);
        }
        if !ps.scroll_x.is_finite()
            || !ps.scroll_y.is_finite()
            || !ps.zoom.is_finite()
            || ps.zoom <= 0.0
        {
            return Err(SharedMutationError::InvalidPageState);
        }
    }
    if !is_valid_rank(&input.rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let stamp = clock.tick(now_ms);
    let record = SharedTabRecord {
        tab_id: input.tab_id.clone(),
        space_id: input.space_id,
        profile_id: input.profile_id,
        section: input.section,
        folder_id: if input.section == SharedTabSection::Pinned {
            input.folder_id
        } else {
            None
        },
        rank: input.rank,
        url: input.url,
        title: input.title,
        favicon_url: input.favicon_url,
        engine_hint: input.engine_hint,
        origin_machine_id: input.origin_machine_id,
        origin_workspace_key: input.origin_workspace_key,
        created_at: now_ms,
        placement_stamp: stamp.clone(),
        content_stamp: stamp,
        closed_stamp: None,
        page_state: input.page_state,
        extra: BTreeMap::new(),
    };
    state.tabs.insert(input.tab_id, record.clone());
    Ok(record)
}

/// Moves a shared tab locally, updating ONLY its placement register (`placementStamp`) and never
/// renumbering sibling tabs or modifying `contentStamp` or `extra`.
///
/// # Errors
/// Returns [`SharedMutationError`] if the tab is missing, closed, private, or has an invalid rank.
#[allow(clippy::too_many_arguments)]
pub fn move_tab(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    tab_id: &str,
    space_id: impl Into<String>,
    profile_id: impl Into<String>,
    section: SharedTabSection,
    folder_id: Option<String>,
    rank: impl Into<String>,
) -> Result<SharedTabRecord, SharedMutationError> {
    let space_id = space_id.into();
    let profile_id = profile_id.into();
    let rank = rank.into();
    if !is_valid_record_id(&space_id) {
        return Err(SharedMutationError::InvalidId);
    }
    if folder_id
        .as_deref()
        .is_some_and(|fid| !is_valid_record_id(fid))
    {
        return Err(SharedMutationError::InvalidId);
    }
    if is_private_profile(&profile_id) {
        return Err(SharedMutationError::PrivateNotSyncable);
    }
    if !is_valid_rank(&rank) {
        return Err(SharedMutationError::InvalidRank(RankError::InvalidRank));
    }
    let existing = state
        .tabs
        .get(tab_id)
        .ok_or(SharedMutationError::NotFound)?;
    if existing.is_closed() {
        return Err(SharedMutationError::AlreadyClosed);
    }
    let placement_stamp = clock.tick_above(now_ms, Some(&existing.placement_stamp));
    let updated = SharedTabRecord {
        space_id,
        profile_id,
        section,
        folder_id: if section == SharedTabSection::Pinned {
            folder_id
        } else {
            None
        },
        rank,
        placement_stamp,
        ..existing.clone()
    };
    state.tabs.insert(updated.tab_id.clone(), updated.clone());
    Ok(updated)
}

/// Navigates or updates the content of a shared tab locally, updating ONLY its content register
/// (`contentStamp`) while preserving `placementStamp` and `extra`.
///
/// # Errors
/// Returns [`SharedMutationError`] if the tab is missing, closed, or the URL/favicon/pageState
/// URL is unsafe.
#[allow(clippy::too_many_arguments)]
pub fn navigate_tab(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    tab_id: &str,
    url: impl Into<String>,
    title: impl Into<String>,
    favicon_url: Option<String>,
    page_state: Option<TabPageState>,
) -> Result<SharedTabRecord, SharedMutationError> {
    let url = url.into();
    let title = title.into();
    if !is_syncable_shared_tab_url(&url) {
        return Err(SharedMutationError::UnsafeUrl);
    }
    if favicon_url
        .as_deref()
        .is_some_and(|u| !u.is_empty() && !is_safe_favicon_url(u))
    {
        return Err(SharedMutationError::UnsafeUrl);
    }
    if let Some(ps) = &page_state {
        if !ps.for_url.is_empty() && !is_syncable_shared_tab_url(&ps.for_url) {
            return Err(SharedMutationError::UnsafeUrl);
        }
        if !ps.scroll_x.is_finite()
            || !ps.scroll_y.is_finite()
            || !ps.zoom.is_finite()
            || ps.zoom <= 0.0
        {
            return Err(SharedMutationError::InvalidPageState);
        }
    }
    let existing = state
        .tabs
        .get(tab_id)
        .ok_or(SharedMutationError::NotFound)?;
    if existing.is_closed() {
        return Err(SharedMutationError::AlreadyClosed);
    }
    let content_stamp = clock.tick_above(now_ms, Some(&existing.content_stamp));
    let updated = SharedTabRecord {
        url,
        title,
        favicon_url,
        page_state,
        content_stamp,
        ..existing.clone()
    };
    state.tabs.insert(updated.tab_id.clone(), updated.clone());
    Ok(updated)
}

/// Closes a shared tab locally by setting its final `closedStamp` tombstone. Reopening must
/// create a new tab with a fresh `tabId`.
///
/// # Errors
/// Returns [`SharedMutationError::NotFound`] if the tab does not exist.
pub fn close_tab(
    state: &mut SharedBrowserState,
    clock: &mut HlcClock,
    now_ms: i64,
    tab_id: &str,
) -> Result<SharedTabRecord, SharedMutationError> {
    let existing = state
        .tabs
        .get(tab_id)
        .ok_or(SharedMutationError::NotFound)?;
    let mut floor = std::cmp::max(&existing.placement_stamp, &existing.content_stamp);
    if let Some(closed) = &existing.closed_stamp {
        floor = std::cmp::max(floor, closed);
    }
    let closed_stamp = clock.tick_above(now_ms, Some(floor));
    let closed = SharedTabRecord {
        closed_stamp: Some(closed_stamp),
        ..existing.clone()
    };
    state.tabs.insert(closed.tab_id.clone(), closed.clone());
    Ok(closed)
}

/// Summary of name-based merges, local duplicate profile numbering, and `originMachineId`-gated
/// tab deduplication applied during first-sync reconciliation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FirstSyncReconcileResult {
    /// Local profiles that both had a directory on this machine and shared a trimmed
    /// case-insensitive name: `profileId -> disambiguated name` (e.g. `"Work 2"`).
    pub disambiguated_profiles: BTreeMap<String, String>,
    /// Merged profiles: `loserProfileId -> winningProfileId` (lowest UUID wins; `"default"` wins
    /// if present).
    pub profile_aliases: BTreeMap<String, String>,
    /// Merged spaces: `loserSpaceId -> winningSpaceId` (lowest UUID wins; `"space-default"` wins
    /// if present).
    pub space_aliases: BTreeMap<String, String>,
    /// Deduplicated tabs: `closedDuplicateTabId -> survivingTabId` (collapsed only when `url`,
    /// `spaceId`, `section`, and non-empty `originMachineId` all match).
    pub tab_aliases: BTreeMap<String, String>,
    /// `true` if any record or local `profileDirs` entry changed.
    pub changed: bool,
}

fn normalized_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn pick_canonical_profile_id(ids: &[String]) -> String {
    if ids.iter().any(|id| id == DEFAULT_PROFILE_ID) {
        return DEFAULT_PROFILE_ID.to_string();
    }
    ids.iter().min().cloned().unwrap_or_default()
}

fn pick_canonical_space_id(ids: &[String]) -> String {
    if ids.iter().any(|id| id == DEFAULT_SPACE_ID) {
        return DEFAULT_SPACE_ID.to_string();
    }
    ids.iter().min().cloned().unwrap_or_default()
}

fn has_local_profile_dir(local_profile_dirs: &BTreeMap<String, String>, profile_id: &str) -> bool {
    local_profile_dirs
        .get(profile_id)
        .is_some_and(|dir| !dir.trim().is_empty())
}

/// Disambiguates local profiles on THIS machine that share the same trimmed case-insensitive name
/// and BOTH have a local storage directory in `local_profile_dirs`.
///
/// Must run before the first push (and as step 0 of first-sync reconciliation) because other
/// machines cannot see which profile directories exist here. Keeps both profiles and appends
/// `" 2"`, `" 3"`, ... to the higher-UUID duplicates so logins stay separated.
pub fn disambiguate_local_duplicate_profiles(
    state: &mut SharedBrowserState,
    local_profile_dirs: &BTreeMap<String, String>,
    clock: &mut HlcClock,
    now_ms: i64,
) -> BTreeMap<String, String> {
    let mut used_names: BTreeSet<String> = state
        .profiles
        .values()
        .filter(|profile| !profile.is_deleted() && !is_private_profile(&profile.profile_id))
        .map(|profile| normalized_name_key(&profile.name))
        .filter(|key| !key.is_empty())
        .collect();

    let mut local_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for profile in state.profiles.values() {
        if profile.is_deleted() || is_private_profile(&profile.profile_id) {
            continue;
        }
        if !has_local_profile_dir(local_profile_dirs, &profile.profile_id) {
            continue;
        }
        let key = normalized_name_key(&profile.name);
        if key.is_empty() {
            continue;
        }
        local_groups
            .entry(key)
            .or_default()
            .push(profile.profile_id.clone());
    }

    let mut renamed = BTreeMap::new();
    for mut ids in local_groups.into_values() {
        if ids.len() <= 1 {
            continue;
        }
        ids.sort_by(|a, b| {
            (a != DEFAULT_PROFILE_ID)
                .cmp(&(b != DEFAULT_PROFILE_ID))
                .then_with(|| a.cmp(b))
        });
        for dup_id in ids.into_iter().skip(1) {
            let Some(existing) = state.profiles.get(&dup_id).cloned() else {
                continue;
            };
            let base = existing.name.trim();
            let mut suffix = 2u32;
            let next_name = loop {
                let candidate = format!("{base} {suffix}");
                let candidate_key = normalized_name_key(&candidate);
                if used_names.insert(candidate_key) {
                    break candidate;
                }
                suffix = suffix.saturating_add(1);
            };
            if update_profile(
                state,
                clock,
                now_ms,
                &dup_id,
                next_name.clone(),
                existing.color.clone(),
                existing.icon.clone(),
                existing.rank.clone(),
            )
            .is_ok()
            {
                renamed.insert(dup_id, next_name);
            }
        }
    }
    renamed
}

/// First-sync reconciliation (runs at first sync only, never at local import):
///
/// 1. **Profiles first**:
///    * Never merges two profiles that both have a local directory on this machine — keeps both
///      and appends a number to one name ([`disambiguate_local_duplicate_profiles`]).
///    * Merges remaining live profiles with the same trimmed case-insensitive name: lowest UUID
///      wins (`"default"` wins if present), others become tombstoned aliases, spaces and tabs
///      re-point to the winning profile, and `local_profile_dirs` keeps pointing at this machine's
///      existing directory under the winning `profileId` so logins stay intact.
/// 2. **Spaces second**:
///    * Merges live spaces with the same trimmed case-insensitive name: lowest UUID wins
///      (`"space-default"` wins if present), others become tombstoned aliases, and folders/tabs
///      re-point to the winning space.
/// 3. **Tabs third**:
///    * Collapses live tabs with equal `(url, spaceId, section)` ONLY when they also share a
///      non-empty `originMachineId` (lowest `tabId` wins; duplicates are closed).
pub fn reconcile_first_sync(
    state: &mut SharedBrowserState,
    local_profile_dirs: &mut BTreeMap<String, String>,
    clock: &mut HlcClock,
    now_ms: i64,
) -> FirstSyncReconcileResult {
    let mut result = FirstSyncReconcileResult::default();
    let mut profile_dirs_changed = false;

    // 1a. Number local duplicate profiles that both have directories on this machine.
    result.disambiguated_profiles =
        disambiguate_local_duplicate_profiles(state, local_profile_dirs, clock, now_ms);

    // 1b. Merge same trimmed case-insensitive profile names (at most one per group has a local dir).
    let mut profile_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for profile in state.profiles.values() {
        if profile.is_deleted() || is_private_profile(&profile.profile_id) {
            continue;
        }
        let key = normalized_name_key(&profile.name);
        if key.is_empty() {
            continue;
        }
        profile_groups
            .entry(key)
            .or_default()
            .push(profile.profile_id.clone());
    }
    for ids in profile_groups.into_values() {
        if ids.len() <= 1 {
            continue;
        }
        let winner_id = pick_canonical_profile_id(&ids);
        if !has_local_profile_dir(local_profile_dirs, &winner_id) {
            if let Some(local_dir) = ids
                .iter()
                .filter(|id| id.as_str() != winner_id.as_str())
                .find_map(|id| local_profile_dirs.get(id).cloned())
                .filter(|dir| !dir.trim().is_empty())
            {
                local_profile_dirs.insert(winner_id.clone(), local_dir);
                profile_dirs_changed = true;
            }
        }
        for loser_id in ids {
            if loser_id == winner_id {
                continue;
            }
            if delete_profile(state, clock, now_ms, &loser_id).is_ok() {
                result.profile_aliases.insert(loser_id, winner_id.clone());
            }
        }
    }

    // 1c. Re-point spaces and tabs referencing aliased profiles.
    if !result.profile_aliases.is_empty() {
        let space_updates: Vec<(String, String)> = state
            .spaces
            .values()
            .filter(|space| !space.is_deleted())
            .filter_map(|space| {
                result
                    .profile_aliases
                    .get(&space.profile_id)
                    .map(|winner| (space.space_id.clone(), winner.clone()))
            })
            .collect();
        for (space_id, winner_profile_id) in space_updates {
            if let Some(existing) = state.spaces.get(&space_id).cloned() {
                let _ = update_space(
                    state,
                    clock,
                    now_ms,
                    &space_id,
                    existing.name,
                    existing.color,
                    existing.icon,
                    winner_profile_id,
                    existing.rank,
                );
            }
        }

        let tab_updates: Vec<(String, String)> = state
            .tabs
            .values()
            .filter(|tab| !tab.is_closed() && !is_private_profile(&tab.profile_id))
            .filter_map(|tab| {
                result
                    .profile_aliases
                    .get(&tab.profile_id)
                    .map(|winner| (tab.tab_id.clone(), winner.clone()))
            })
            .collect();
        for (tab_id, winner_profile_id) in tab_updates {
            if let Some(existing) = state.tabs.get(&tab_id).cloned() {
                let _ = move_tab(
                    state,
                    clock,
                    now_ms,
                    &tab_id,
                    existing.space_id,
                    winner_profile_id,
                    existing.section,
                    existing.folder_id,
                    existing.rank,
                );
            }
        }
    }

    // 2a. Merge same trimmed case-insensitive space names (lowest UUID wins; `space-default` fixed).
    let mut space_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for space in state.spaces.values() {
        if space.is_deleted() || is_private_profile(&space.profile_id) {
            continue;
        }
        let key = normalized_name_key(&space.name);
        if key.is_empty() {
            continue;
        }
        space_groups
            .entry(key)
            .or_default()
            .push(space.space_id.clone());
    }
    for ids in space_groups.into_values() {
        if ids.len() <= 1 {
            continue;
        }
        let winner_id = pick_canonical_space_id(&ids);
        for loser_id in ids {
            if loser_id == winner_id {
                continue;
            }
            if delete_space(state, clock, now_ms, &loser_id).is_ok() {
                result.space_aliases.insert(loser_id, winner_id.clone());
            }
        }
    }

    // 2b. Re-point folders and tabs referencing aliased spaces.
    if !result.space_aliases.is_empty() {
        let folder_updates: Vec<(String, String)> = state
            .folders
            .values()
            .filter(|folder| !folder.is_deleted())
            .filter_map(|folder| {
                result
                    .space_aliases
                    .get(&folder.space_id)
                    .map(|winner| (folder.folder_id.clone(), winner.clone()))
            })
            .collect();
        for (folder_id, winner_space_id) in folder_updates {
            if let Some(existing) = state.folders.get(&folder_id).cloned() {
                let _ = update_folder(
                    state,
                    clock,
                    now_ms,
                    &folder_id,
                    winner_space_id,
                    existing.name,
                    existing.parent_id,
                    existing.rank,
                );
            }
        }

        let tab_updates: Vec<(String, String)> = state
            .tabs
            .values()
            .filter(|tab| !tab.is_closed() && !is_private_profile(&tab.profile_id))
            .filter_map(|tab| {
                result
                    .space_aliases
                    .get(&tab.space_id)
                    .map(|winner| (tab.tab_id.clone(), winner.clone()))
            })
            .collect();
        for (tab_id, winner_space_id) in tab_updates {
            if let Some(existing) = state.tabs.get(&tab_id).cloned() {
                let _ = move_tab(
                    state,
                    clock,
                    now_ms,
                    &tab_id,
                    winner_space_id,
                    existing.profile_id,
                    existing.section,
                    existing.folder_id,
                    existing.rank,
                );
            }
        }
    }

    // 3. Collapse tabs with equal `(url, spaceId, section)` ONLY when they also share a non-empty
    //    `originMachineId` (lowest `tabId` wins).
    let mut tab_groups: BTreeMap<(String, String, SharedTabSection, String), Vec<String>> =
        BTreeMap::new();
    for tab in state.tabs.values() {
        if tab.is_closed() || is_private_profile(&tab.profile_id) {
            continue;
        }
        let origin = tab.origin_machine_id.trim();
        if origin.is_empty() {
            continue;
        }
        tab_groups
            .entry((
                tab.url.trim().to_string(),
                tab.space_id.clone(),
                tab.section,
                origin.to_string(),
            ))
            .or_default()
            .push(tab.tab_id.clone());
    }
    for mut tab_ids in tab_groups.into_values() {
        if tab_ids.len() <= 1 {
            continue;
        }
        tab_ids.sort();
        let winner_id = tab_ids[0].clone();
        for loser_id in tab_ids.into_iter().skip(1) {
            if close_tab(state, clock, now_ms, &loser_id).is_ok() {
                result.tab_aliases.insert(loser_id, winner_id.clone());
            }
        }
    }

    result.changed = profile_dirs_changed
        || !result.disambiguated_profiles.is_empty()
        || !result.profile_aliases.is_empty()
        || !result.space_aliases.is_empty()
        || !result.tab_aliases.is_empty();
    result
}

#[cfg(test)]
#[path = "shared_merge_tests.rs"]
mod tests;
