use super::*;
use crate::browser::library::bookmarks::BookmarkStore;
use crate::browser::library::history::history_guid;

const ME: &str = "device-a";
const PEER: &str = "device-b";

fn folder(
    id: &str,
    name: &str,
    parent: &str,
    position: u32,
    updated_at: i64,
    device: &str,
) -> BookmarkRecord {
    BookmarkRecord {
        id: id.into(),
        kind: BookmarkKind::Folder,
        title: name.into(),
        url: None,
        parent_id: parent.into(),
        position,
        created_at: 1,
        updated_at,
        device_id: device.into(),
        deleted: false,
    }
}

fn mark(
    id: &str,
    title: &str,
    parent: &str,
    position: u32,
    updated_at: i64,
    device: &str,
) -> BookmarkRecord {
    BookmarkRecord {
        kind: BookmarkKind::Bookmark,
        url: Some(format!("https://{id}.example/")),
        ..folder(id, title, parent, position, updated_at, device)
    }
}

fn tombstone(id: &str, deleted_at: i64, device: &str) -> BookmarkRecord {
    BookmarkRecord {
        deleted: true,
        ..mark(id, "", "", 0, deleted_at, device)
    }
}

fn tree_from(records: &[BookmarkRecord]) -> BookmarkTree {
    merge_bookmarks(&BookmarkTree::default(), records, ME, 0)
}

fn find<'a>(tree: &'a BookmarkTree, id: &str) -> Option<&'a Bookmark> {
    tree.bookmarks.iter().find(|b| b.id == id)
}

#[test]
fn the_later_edit_wins_per_record_and_the_device_id_breaks_ties() {
    let local = tree_from(&[mark("x", "local", BAR_ROOT, 0, 10, ME)]);
    let merged = merge_bookmarks(
        &local,
        &[mark("x", "remote", BAR_ROOT, 0, 20, PEER)],
        ME,
        100,
    );
    assert_eq!(find(&merged, "x").unwrap().title, "remote");
    assert_eq!(find(&merged, "x").unwrap().device_id, PEER);

    let merged = merge_bookmarks(&local, &[mark("x", "older", BAR_ROOT, 0, 5, PEER)], ME, 100);
    assert_eq!(find(&merged, "x").unwrap().title, "local");

    // Equal times: the larger device id wins on every device.
    let merged = merge_bookmarks(&local, &[mark("x", "tie", BAR_ROOT, 0, 10, PEER)], ME, 100);
    assert_eq!(
        find(&merged, "x").unwrap().title,
        "tie",
        "device-b > device-a"
    );
    let peer_view = merge_bookmarks(
        &merge_bookmarks(
            &BookmarkTree::default(),
            &[mark("x", "tie", BAR_ROOT, 0, 10, "")],
            PEER,
            0,
        ),
        &[mark("x", "local", BAR_ROOT, 0, 10, ME)],
        PEER,
        100,
    );
    assert_eq!(find(&peer_view, "x").unwrap().title, "tie");
}

#[test]
fn a_tombstone_beats_an_older_edit_and_loses_to_a_newer_one() {
    let local = tree_from(&[mark("x", "kept", BAR_ROOT, 0, 10, ME)]);
    let deleted = merge_bookmarks(&local, &[tombstone("x", 20, PEER)], ME, 100);
    assert!(find(&deleted, "x").is_none());
    assert_eq!(deleted.tombstones.len(), 1);
    assert_eq!(deleted.tombstones[0].deleted_at, 20);

    let edited_later = tree_from(&[mark("x", "edited", BAR_ROOT, 0, 30, ME)]);
    let resurrected = merge_bookmarks(&edited_later, &[tombstone("x", 20, PEER)], ME, 100);
    assert_eq!(find(&resurrected, "x").unwrap().title, "edited");
    assert!(resurrected.tombstones.is_empty());
}

#[test]
fn a_local_delete_produces_a_tombstone_record_that_syncs() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = BookmarkStore::open(BookmarkStore::default_path(dir.path()));
    let folder = store.create_folder("Work", BAR_ROOT).unwrap();
    let inner = store
        .add_bookmark("Inner", "https://inner.example/", &folder.id)
        .unwrap();
    store.delete(&folder.id).unwrap();
    let records = bookmark_records(store.tree(), ME);
    assert!(records[&folder.id].deleted);
    assert!(
        records[&inner.id].deleted,
        "children of a deleted folder are tombstoned too"
    );
    assert_eq!(
        records[&inner.id].device_id, ME,
        "an empty device id means this device"
    );
}

#[test]
fn moves_merge_by_record_and_a_concurrent_edit_and_move_both_survive_when_on_different_records() {
    let base = [
        folder("f1", "One", BAR_ROOT, 0, 1, ME),
        folder("f2", "Two", BAR_ROOT, 1, 1, ME),
        mark("a", "A", "f1", 0, 1, ME),
        mark("b", "B", "f1", 1, 1, ME),
    ];
    let local = tree_from(&base);
    // This device renamed b; the peer moved a into f2.
    let local = merge_bookmarks(&local, &[mark("b", "B renamed", "f1", 1, 5, ME)], ME, 5);
    let merged = merge_bookmarks(&local, &[mark("a", "A", "f2", 0, 6, PEER)], ME, 6);
    assert_eq!(find(&merged, "a").unwrap().parent_id, "f2");
    assert_eq!(find(&merged, "b").unwrap().title, "B renamed");
}

#[test]
fn an_item_added_to_a_folder_deleted_elsewhere_moves_to_other_bookmarks() {
    let local = tree_from(&[
        folder("f", "Trip", BAR_ROOT, 0, 1, ME),
        mark("new", "New", "f", 0, 50, ME),
    ]);
    let merged = merge_bookmarks(&local, &[tombstone("f", 40, PEER)], ME, 100);
    let rescued = find(&merged, "new").unwrap();
    assert_eq!(rescued.parent_id, OTHER_ROOT);
    assert!(
        rescued.updated_at >= 100,
        "the rescue is a new edit so it reaches the peer"
    );
    assert!(merged.folders.is_empty());
}

#[test]
fn concurrent_folder_moves_that_form_a_cycle_are_broken_deterministically() {
    let base = [
        folder("x", "X", BAR_ROOT, 0, 1, ME),
        folder("y", "Y", BAR_ROOT, 1, 1, ME),
    ];
    // This device moved x into y (t=10); the peer moved y into x (t=20).
    let local = merge_bookmarks(
        &tree_from(&base),
        &[folder("x", "X", "y", 0, 10, ME)],
        ME,
        10,
    );
    let merged = merge_bookmarks(&local, &[folder("y", "Y", "x", 0, 20, PEER)], ME, 30);
    let parent_of = |tree: &BookmarkTree, id: &str| {
        tree.folders
            .iter()
            .find(|f| f.id == id)
            .unwrap()
            .parent_id
            .clone()
    };
    // The older move (x into y) is undone by moving x to Other bookmarks; y stays in x.
    assert_eq!(parent_of(&merged, "x"), OTHER_ROOT);
    assert_eq!(parent_of(&merged, "y"), "x");

    // The peer, seeing the same records in the other order, reaches the same parents.
    let peer_local = merge_bookmarks(
        &merge_bookmarks(&BookmarkTree::default(), &base, PEER, 0),
        &[folder("y", "Y", "x", 0, 20, "")],
        PEER,
        20,
    );
    let peer = merge_bookmarks(&peer_local, &[folder("x", "X", "y", 0, 10, ME)], PEER, 30);
    assert_eq!(parent_of(&peer, "x"), OTHER_ROOT);
    assert_eq!(parent_of(&peer, "y"), "x");
}

#[test]
fn malformed_or_unsafe_remote_bookmarks_are_ignored() {
    let mut script = mark("evil", "Evil", BAR_ROOT, 0, 99, PEER);
    script.url = Some("javascript:alert(1)".into());
    let root = folder(BAR_ROOT, "Hijack", OTHER_ROOT, 0, 99, PEER);
    let merged = merge_bookmarks(&BookmarkTree::default(), &[script, root], ME, 100);
    assert!(merged.bookmarks.is_empty());
    assert!(merged.folders.is_empty());
}

#[test]
fn merging_is_idempotent_and_order_independent() {
    let a = [mark("1", "one", BAR_ROOT, 0, 3, ME), tombstone("2", 4, ME)];
    let b = [
        mark("2", "two", BAR_ROOT, 1, 2, PEER),
        mark("1", "uno", BAR_ROOT, 0, 5, PEER),
    ];
    let ab = merge_bookmarks(&tree_from(&a), &b, ME, 10);
    let ba = merge_bookmarks(
        &merge_bookmarks(&BookmarkTree::default(), &b, ME, 0),
        &a,
        ME,
        10,
    );
    assert_eq!(ab, ba);
    let again = merge_bookmarks(&ab, &b, ME, 11);
    assert_eq!(again, ab);
}

fn url_state(url: &str, visits: &[i64], updated_at: i64, device: &str) -> HistoryUrlState {
    HistoryUrlState {
        guid: history_guid(url),
        url: url.into(),
        title: Some(format!("title from {device}")),
        visit_count: u32::try_from(visits.len()).unwrap(),
        visits: visits.to_vec(),
        updated_at,
        device_id: device.into(),
        deleted_at: None,
    }
}

#[test]
fn history_visits_are_unioned_deduplicated_and_capped() {
    let local = url_state("https://a.example/", &[1, 3, 5], 5, "");
    let remote = url_state("https://a.example/", &[2, 3, 6], 6, PEER);
    let merged = merge_history_url(Some(&local), &remote, &[], ME);
    assert_eq!(merged.visits, vec![6, 5, 3, 2, 1]);
    assert_eq!(
        merged.title.as_deref(),
        Some(&*format!("title from {PEER}"))
    );
    assert_eq!(merged.visit_count, 5);

    let many: Vec<i64> = (1..=80).collect();
    let capped = merge_history_url(
        Some(&local),
        &url_state("https://a.example/", &many, 1, PEER),
        &[],
        ME,
    );
    assert_eq!(capped.visits.len(), 50);
    assert_eq!(capped.visits[0], 80);
}

#[test]
fn a_history_tombstone_deletes_only_visits_at_or_before_it() {
    let local = url_state("https://a.example/", &[10, 20, 30], 30, "");
    let mut remote = url_state("https://a.example/", &[], 25, PEER);
    remote.deleted_at = Some(25);
    let merged = merge_history_url(Some(&local), &remote, &[], ME);
    assert_eq!(merged.visits, vec![30], "a visit after the delete survives");
    assert_eq!(merged.deleted_at, Some(25));

    let gone = merge_history_url(
        Some(&url_state("https://a.example/", &[10], 10, "")),
        &remote,
        &[],
        ME,
    );
    assert!(gone.visits.is_empty());
    assert_eq!(gone.visit_count, 0);
}

#[test]
fn cleared_ranges_drop_remote_visits_inside_them() {
    let range = ClearedRange {
        id: "range-1".into(),
        from: 100,
        to: 200,
        created_at: 300,
        device_id: ME.into(),
    };
    let remote = url_state("https://a.example/", &[50, 150, 250], 250, PEER);
    let merged = merge_history_url(None, &remote, &[range], ME);
    assert_eq!(merged.visits, vec![250, 50]);
}

#[test]
fn settings_follow_the_last_writer() {
    let local = SettingRecord {
        key: "homePage".into(),
        value: "a".into(),
        updated_at: 5,
        device_id: ME.into(),
        deleted: false,
    };
    let remote = SettingRecord {
        value: "b".into(),
        updated_at: 6,
        device_id: PEER.into(),
        ..local.clone()
    };
    assert_eq!(merge_setting(Some(&local), &remote).value, "b");
    let stale = SettingRecord {
        updated_at: 4,
        ..remote
    };
    assert_eq!(merge_setting(Some(&local), &stale).value, "a");
}
