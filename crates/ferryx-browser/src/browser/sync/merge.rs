//! Merge rules. Pure functions: every device that sees the same records computes the same result.
//!
//! * Bookmarks and folders: last writer wins per record by `(updatedAt, deviceId)`, tombstones
//!   included, so a delete beats an older edit and a newer edit beats an older delete. A move is
//!   an edit of `parentId`/`position`. After the per-record merge the tree is repaired: a record
//!   whose parent folder no longer exists moves to "Other bookmarks" (nothing is lost when one
//!   device deletes a folder another device just added to), and a cycle made by two concurrent
//!   folder moves is broken by moving the oldest-moved folder in it to "Other bookmarks".
//! * History: per URL, visits are unioned and capped at the newest 50; a tombstone deletes the
//!   visits at or before its time; cleared ranges delete the visits inside them; the title
//!   follows the newer record.
//! * Settings and tabs: last writer wins per record.

use std::collections::{BTreeMap, BTreeSet};

use crate::browser::library::bookmarks::{
    Bookmark, BookmarkFolder, BookmarkTombstone, BookmarkTree, BAR_ROOT, OTHER_ROOT,
};
use crate::browser::library::history::{ClearedRange, HistoryUrlState, VISITS_PER_URL};

use super::model::{is_syncable_url, newer, BookmarkKind, BookmarkRecord, SettingRecord};
pub use super::shared_merge::*;

fn fill(device_id: &str, local_device: &str) -> String {
    if device_id.is_empty() {
        local_device.to_string()
    } else {
        device_id.to_string()
    }
}

fn unfill(device_id: String, local_device: &str) -> String {
    if device_id == local_device {
        String::new()
    } else {
        device_id
    }
}

/// The tree as sync records (tombstones included), with this device's empty ids filled in.
#[must_use]
pub fn bookmark_records(
    tree: &BookmarkTree,
    local_device: &str,
) -> BTreeMap<String, BookmarkRecord> {
    let mut out = BTreeMap::new();
    for tombstone in &tree.tombstones {
        out.insert(
            tombstone.id.clone(),
            BookmarkRecord {
                id: tombstone.id.clone(),
                kind: BookmarkKind::Bookmark,
                title: String::new(),
                url: None,
                parent_id: String::new(),
                position: 0,
                created_at: 0,
                updated_at: tombstone.deleted_at,
                device_id: fill(&tombstone.device_id, local_device),
                deleted: true,
            },
        );
    }
    // A live record supersedes a stale tombstone with the same id.
    for folder in &tree.folders {
        let record = BookmarkRecord {
            id: folder.id.clone(),
            kind: BookmarkKind::Folder,
            title: folder.name.clone(),
            url: None,
            parent_id: folder.parent_id.clone(),
            position: folder.position,
            created_at: folder.created_at,
            updated_at: folder.updated_at,
            device_id: fill(&folder.device_id, local_device),
            deleted: false,
        };
        insert_newer(&mut out, record);
    }
    for mark in &tree.bookmarks {
        let record = BookmarkRecord {
            id: mark.id.clone(),
            kind: BookmarkKind::Bookmark,
            title: mark.title.clone(),
            url: Some(mark.url.clone()),
            parent_id: mark.parent_id.clone(),
            position: mark.position,
            created_at: mark.created_at,
            updated_at: mark.updated_at,
            device_id: fill(&mark.device_id, local_device),
            deleted: false,
        };
        insert_newer(&mut out, record);
    }
    out
}

fn insert_newer(out: &mut BTreeMap<String, BookmarkRecord>, record: BookmarkRecord) {
    match out.get(&record.id) {
        Some(existing) if !newer(record.stamp(), existing.stamp()) => {}
        _ => {
            out.insert(record.id.clone(), record);
        }
    }
}

/// Whether a remote bookmark record is well-formed enough to apply.
fn acceptable(record: &BookmarkRecord) -> bool {
    if record.id.is_empty()
        || record.id == BAR_ROOT
        || record.id == OTHER_ROOT
        || record.id.len() > 128
    {
        return false;
    }
    if record.deleted {
        return true;
    }
    match record.kind {
        BookmarkKind::Bookmark => record.url.as_deref().is_some_and(is_syncable_url_or_file),
        BookmarkKind::Folder => !record.title.trim().is_empty(),
    }
}

fn is_syncable_url_or_file(url: &str) -> bool {
    is_syncable_url(url) || url.trim().to_ascii_lowercase().starts_with("file://")
}

/// Merges remote bookmark records into `local` and repairs the tree. `now` stamps the records
/// the repair had to move.
#[must_use]
pub fn merge_bookmarks(
    local: &BookmarkTree,
    remote: &[BookmarkRecord],
    local_device: &str,
    now: i64,
) -> BookmarkTree {
    let mut records = bookmark_records(local, local_device);
    for record in remote.iter().filter(|record| acceptable(record)) {
        match records.get(&record.id) {
            Some(existing) if !newer(record.stamp(), existing.stamp()) => {}
            _ => {
                records.insert(record.id.clone(), record.clone());
            }
        }
    }
    repair(&mut records, local_device, now);
    let mut tree = BookmarkTree {
        version: local.version,
        ..BookmarkTree::default()
    };
    for record in records.into_values() {
        let device_id = unfill(record.device_id, local_device);
        if record.deleted {
            tree.tombstones.push(BookmarkTombstone {
                id: record.id,
                deleted_at: record.updated_at,
                device_id,
            });
            continue;
        }
        match record.kind {
            BookmarkKind::Folder => tree.folders.push(BookmarkFolder {
                id: record.id,
                name: record.title,
                parent_id: record.parent_id,
                position: record.position,
                created_at: record.created_at,
                updated_at: record.updated_at,
                device_id,
            }),
            BookmarkKind::Bookmark => tree.bookmarks.push(Bookmark {
                id: record.id,
                title: record.title,
                url: record.url.unwrap_or_default(),
                parent_id: record.parent_id,
                position: record.position,
                created_at: record.created_at,
                updated_at: record.updated_at,
                device_id,
            }),
        }
    }
    // Keep the file order stable: the store's own order is creation order.
    tree.folders
        .sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    tree.bookmarks
        .sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    tree
}

fn rescue(record: &mut BookmarkRecord, local_device: &str, now: i64, position: u32) {
    record.parent_id = OTHER_ROOT.to_string();
    record.position = position;
    record.updated_at = now.max(record.updated_at + 1);
    record.device_id = local_device.to_string();
}

fn repair(records: &mut BTreeMap<String, BookmarkRecord>, local_device: &str, now: i64) {
    let live_folders: BTreeSet<String> = records
        .values()
        .filter(|record| !record.deleted && record.kind == BookmarkKind::Folder)
        .map(|record| record.id.clone())
        .collect();
    let mut next_other = records
        .values()
        .filter(|record| !record.deleted && record.parent_id == OTHER_ROOT)
        .map(|record| record.position + 1)
        .max()
        .unwrap_or(0);

    // Orphans: a parent that is neither a root nor a live folder.
    let orphans: Vec<String> = records
        .values()
        .filter(|record| !record.deleted)
        .filter(|record| {
            record.parent_id != BAR_ROOT
                && record.parent_id != OTHER_ROOT
                && (!live_folders.contains(&record.parent_id) || record.parent_id == record.id)
        })
        .map(|record| record.id.clone())
        .collect();
    for id in orphans {
        if let Some(record) = records.get_mut(&id) {
            rescue(record, local_device, now, next_other);
            next_other += 1;
        }
    }

    // Cycles: walk each folder's ancestors; a walk that returns to a visited folder is a cycle.
    loop {
        let parents: BTreeMap<String, String> = records
            .values()
            .filter(|record| !record.deleted && record.kind == BookmarkKind::Folder)
            .map(|record| (record.id.clone(), record.parent_id.clone()))
            .collect();
        let Some(cycle) = find_cycle(&parents) else {
            break;
        };
        let victim = cycle
            .iter()
            .filter_map(|id| records.get(id))
            .min_by(|a, b| {
                (a.updated_at, &a.device_id, &a.id).cmp(&(b.updated_at, &b.device_id, &b.id))
            })
            .map(|record| record.id.clone());
        let Some(victim) = victim else { break };
        if let Some(record) = records.get_mut(&victim) {
            rescue(record, local_device, now, next_other);
            next_other += 1;
        }
    }
}

fn find_cycle(parents: &BTreeMap<String, String>) -> Option<Vec<String>> {
    for start in parents.keys() {
        let mut path = Vec::new();
        let mut seen = BTreeSet::new();
        let mut current = start.clone();
        while let Some(parent) = parents.get(&current) {
            if !seen.insert(current.clone()) {
                let at = path.iter().position(|id| *id == current).unwrap_or(0);
                return Some(path[at..].to_vec());
            }
            path.push(current.clone());
            current = parent.clone();
        }
    }
    None
}

/// Merges one remote history URL into the local state of the same URL.
#[must_use]
pub fn merge_history_url(
    local: Option<&HistoryUrlState>,
    remote: &HistoryUrlState,
    ranges: &[ClearedRange],
    local_device: &str,
) -> HistoryUrlState {
    let remote = HistoryUrlState {
        device_id: fill(&remote.device_id, local_device),
        ..remote.clone()
    };
    let Some(local) = local else {
        return clean_history(remote, ranges);
    };
    let local = HistoryUrlState {
        device_id: fill(&local.device_id, local_device),
        ..local.clone()
    };
    let deleted_at = match (local.deleted_at, remote.deleted_at) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let (winner, loser) = if newer(
        (remote.updated_at, &remote.device_id),
        (local.updated_at, &local.device_id),
    ) {
        (&remote, &local)
    } else {
        (&local, &remote)
    };
    let mut visits: Vec<i64> = local.visits.iter().chain(&remote.visits).copied().collect();
    visits.sort_unstable_by(|a, b| b.cmp(a));
    visits.dedup();
    let merged = HistoryUrlState {
        guid: winner.guid.clone(),
        url: winner.url.clone(),
        title: winner.title.clone().or_else(|| loser.title.clone()),
        visit_count: local.visit_count.max(remote.visit_count),
        visits,
        updated_at: winner.updated_at,
        device_id: winner.device_id.clone(),
        deleted_at,
    };
    clean_history(merged, ranges)
}

/// Applies tombstone and cleared ranges, dedups and caps the visits.
#[must_use]
pub fn clean_history(mut state: HistoryUrlState, ranges: &[ClearedRange]) -> HistoryUrlState {
    state.visits.sort_unstable_by(|a, b| b.cmp(a));
    state.visits.dedup();
    if let Some(deleted_at) = state.deleted_at {
        state.visits.retain(|visit| *visit > deleted_at);
    }
    state.visits.retain(|visit| {
        !ranges
            .iter()
            .any(|range| *visit >= range.from && *visit < range.to)
    });
    state
        .visits
        .truncate(usize::try_from(VISITS_PER_URL).unwrap_or(50));
    let floor = u32::try_from(state.visits.len()).unwrap_or(u32::MAX);
    state.visit_count = if state.visits.is_empty() {
        0
    } else {
        state.visit_count.max(floor)
    };
    state
}

/// Last writer wins for one setting.
#[must_use]
pub fn merge_setting(local: Option<&SettingRecord>, remote: &SettingRecord) -> SettingRecord {
    match local {
        Some(local)
            if !newer(
                (remote.updated_at, &remote.device_id),
                (local.updated_at, &local.device_id),
            ) =>
        {
            local.clone()
        }
        _ => remote.clone(),
    }
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;
