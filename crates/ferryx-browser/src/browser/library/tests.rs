use super::bookmarks::{BookmarkStore, ImportedBookmark, LoadOutcome, BAR_ROOT, OTHER_ROOT};
use super::history::{frecency, history_guid, HistoryStore, ImportedVisit};
use super::recorder::{HistoryRecorder, RecordAction};
use super::suggest::{parse_open_search, suggest_url};
use crate::browser::{BrowserManager, BrowserProfileId, CreateBrowserRequest};

const DAY: i64 = 86_400_000;

fn store_in(dir: &tempfile::TempDir) -> (BookmarkStore, LoadOutcome) {
    BookmarkStore::open(BookmarkStore::default_path(dir.path()))
}

#[test]
fn bookmarks_add_move_delete_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::Fresh);
    let folder = store.create_folder("Work", BAR_ROOT).unwrap();
    let a = store
        .add_bookmark("A", "https://a.example/", BAR_ROOT)
        .unwrap();
    let b = store
        .add_bookmark("", "https://b.example/", BAR_ROOT)
        .unwrap();
    assert_eq!(b.title, "https://b.example/");
    store.move_item(&b.id, &folder.id, None).unwrap();
    store.move_item(&a.id, BAR_ROOT, Some(0)).unwrap();
    store.update(&a.id, Some("A2"), None).unwrap();
    store.save().unwrap();

    let (mut reopened, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::Loaded);
    assert_eq!(
        reopened.children(BAR_ROOT),
        vec![(a.id.clone(), false), (folder.id.clone(), true)]
    );
    assert_eq!(reopened.children(&folder.id), vec![(b.id.clone(), false)]);
    assert_eq!(reopened.search("a2", 10).len(), 1);

    reopened.delete(&folder.id).unwrap();
    reopened.save().unwrap();
    let (again, _) = store_in(&dir);
    assert!(again.tree().folders.is_empty());
    assert_eq!(again.tree().bookmarks.len(), 1);
}

#[test]
fn bookmarks_reject_bad_urls_and_folder_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);
    assert!(store
        .add_bookmark("x", "javascript:alert(1)", BAR_ROOT)
        .is_err());
    assert!(store
        .add_bookmark("x", "https://x.example/", "missing")
        .is_err());
    let outer = store.create_folder("Outer", OTHER_ROOT).unwrap();
    let inner = store.create_folder("Inner", &outer.id).unwrap();
    assert!(store.move_item(&outer.id, &inner.id, None).is_err());
}

#[test]
fn corrupted_bookmark_file_recovers_from_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = BookmarkStore::default_path(dir.path());
    let (mut store, _) = store_in(&dir);
    store
        .add_bookmark("Kept", "https://kept.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();
    // A second save rotates the first good copy into the backup.
    store
        .add_bookmark("Second", "https://second.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();
    std::fs::write(&path, b"{ torn").unwrap();

    let (recovered, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::RecoveredFromBackup);
    assert_eq!(recovered.tree().bookmarks.len(), 1);
    assert_eq!(recovered.tree().bookmarks[0].title, "Kept");
}

#[test]
fn unreadable_store_and_backup_are_moved_aside() {
    let dir = tempfile::tempdir().unwrap();
    let path = BookmarkStore::default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"garbage").unwrap();
    let (store, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::ResetCorrupt);
    assert!(store.tree().bookmarks.is_empty());
    assert!(!path.exists());
    let kept = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("bookmarks.json.corrupt-")
        });
    assert!(kept);
}

#[test]
fn bookmark_import_builds_folders_and_skips_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);
    let entries = vec![
        ImportedBookmark {
            title: "Rust".into(),
            url: "https://rust-lang.org/".into(),
            folder_path: vec!["Dev".into(), "Lang".into()],
        },
        ImportedBookmark {
            title: "Rust".into(),
            url: "https://rust-lang.org/".into(),
            folder_path: vec!["Dev".into(), "Lang".into()],
        },
        ImportedBookmark {
            title: "Top".into(),
            url: "https://top.example/".into(),
            folder_path: vec![],
        },
        ImportedBookmark {
            title: "Bad".into(),
            url: "chrome://settings".into(),
            folder_path: vec![],
        },
    ];
    assert_eq!(store.import(OTHER_ROOT, &entries).unwrap(), 2);
    assert_eq!(store.tree().folders.len(), 2);
    assert!(store.import("nowhere", &entries).is_err());
}

#[test]
fn history_records_counts_and_never_records_private_tabs() {
    let mut history = HistoryStore::open_in_memory().unwrap();
    assert!(history
        .record_visit("https://a.example/", Some("A"), 1_000, false)
        .unwrap());
    assert!(history
        .record_visit("https://a.example/", None, 2_000, false)
        .unwrap());
    assert!(!history
        .record_visit("https://secret.example/", Some("S"), 3_000, true)
        .unwrap());
    assert!(!history
        .record_visit("about:blank", None, 3_000, false)
        .unwrap());
    let all = history.list("", None, 100).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].visit_count, 2);
    assert_eq!(all[0].title.as_deref(), Some("A"));
    assert_eq!(all[0].last_visited_at, 2_000);
}

#[test]
fn history_search_delete_and_clear_range() {
    let mut history = HistoryStore::open_in_memory().unwrap();
    history
        .record_visit("https://docs.example/rust", Some("Rust docs"), 1_000, false)
        .unwrap();
    history
        .record_visit("https://news.example/", Some("News"), 5_000, false)
        .unwrap();
    history
        .record_visit("https://news.example/", Some("News"), 9_000, false)
        .unwrap();
    history
        .record_visit("https://100%.example/", None, 6_000, false)
        .unwrap();
    assert_eq!(history.list("rust docs", None, 10).unwrap().len(), 1);
    assert_eq!(history.list("100%", None, 10).unwrap().len(), 1);
    assert_eq!(history.list("", Some(6_000), 10).unwrap().len(), 1);

    // Clearing [4000, 7000) removes the 100% page and one news visit; news keeps its later visit.
    assert_eq!(history.clear_range(4_000, 7_000).unwrap(), 1);
    let left = history.list("", None, 10).unwrap();
    assert_eq!(
        left.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(),
        vec!["https://news.example/", "https://docs.example/rust"]
    );
    // Clearing the window holding news' last visit recomputes it from the remaining visits.
    history.clear_range(8_000, 10_000).unwrap();
    assert_eq!(history.list("news", None, 10).unwrap().len(), 0);

    assert!(history.delete_url("https://docs.example/rust").unwrap());
    assert!(history.list("", None, 10).unwrap().is_empty());
}

#[test]
fn history_suggest_ranks_by_frecency() {
    let mut history = HistoryStore::open_in_memory().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    history
        .import(&[
            ImportedVisit {
                url: "https://old.example/".into(),
                title: None,
                visited_at: now - 200 * DAY,
                visit_count: 20,
            },
            ImportedVisit {
                url: "https://fresh.example/".into(),
                title: None,
                visited_at: now - DAY,
                visit_count: 3,
            },
        ])
        .unwrap();
    let ranked = history.suggest("example", 5).unwrap();
    assert_eq!(ranked[0].url, "https://fresh.example/");
    assert!(frecency(3, now - DAY, now) > frecency(20, now - 200 * DAY, now));
}

#[test]
fn history_meta_marks_one_time_migration() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    {
        let mut history = HistoryStore::open(&path).unwrap();
        assert_eq!(history.meta("migrated").unwrap(), None);
        history.set_meta("migrated", "1").unwrap();
    }
    let history = HistoryStore::open(&path).unwrap();
    assert_eq!(history.meta("migrated").unwrap().as_deref(), Some("1"));
}

#[test]
fn history_import_once_is_all_or_nothing_and_runs_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    let mut history = HistoryStore::open(&path).unwrap();
    let probe = rusqlite::Connection::open(&path).unwrap();
    let rows = |table: &str| -> i64 {
        probe
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    probe
        .execute_batch(
            "CREATE TRIGGER fail_bad_url BEFORE INSERT ON urls WHEN NEW.url = 'https://bad.example/'
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();
    let visit = |url: &str, visited_at: i64| ImportedVisit {
        url: url.into(),
        title: None,
        visited_at,
        visit_count: 1,
    };
    let visits = [
        visit("https://a.example/", 1_000),
        visit("https://b.example/", 2_000),
        visit("https://bad.example/", 3_000),
        visit("https://c.example/", 4_000),
    ];

    assert!(history.import_once("migrated", "1", &visits).is_err());
    assert_eq!((rows("urls"), rows("visits")), (0, 0));
    assert_eq!(history.meta("migrated").unwrap(), None);

    probe.execute_batch("DROP TRIGGER fail_bad_url;").unwrap();
    assert_eq!(
        history.import_once("migrated", "1", &visits).unwrap(),
        Some(4)
    );
    assert_eq!((rows("urls"), rows("visits")), (4, 4));
    assert_eq!(history.meta("migrated").unwrap().as_deref(), Some("1"));
    assert_eq!(history.import_once("migrated", "2", &visits).unwrap(), None);
    assert_eq!((rows("urls"), rows("visits")), (4, 4));
}

fn session(manager: &BrowserManager, id: &str, profile: Option<BrowserProfileId>) {
    manager
        .register_session(CreateBrowserRequest {
            browser_id: Some(id.into()),
            workspace_id: None,
            worktree_path: None,
            url: "about:blank".into(),
            profile,
            zoom_factor: None,
            bounds: None,
            visible: None,
        })
        .unwrap();
}

#[test]
fn recorder_records_one_visit_per_settled_url_then_titles() {
    let manager = BrowserManager::new();
    session(&manager, "b1", None);
    let recorder = HistoryRecorder::default();
    let settle = |url: Option<&str>, title: Option<&str>, loading: bool| {
        manager
            .update_navigation_state(
                "b1",
                url.map(Into::into),
                title.map(Into::into),
                Some(loading),
                None,
                None,
                None,
            )
            .unwrap()
    };
    // Disabled until the UI reports the history setting.
    assert_eq!(
        recorder.observe(&settle(Some("https://a.example/"), None, false)),
        None
    );
    recorder.set_enabled(true);
    assert_eq!(
        recorder.observe(&settle(Some("https://b.example/"), None, true)),
        None
    );
    assert_eq!(
        recorder.observe(&settle(None, None, false)),
        Some(RecordAction::Visit {
            url: "https://b.example/".into(),
            title: None
        })
    );
    assert_eq!(
        recorder.observe(&settle(None, Some("B"), false)),
        Some(RecordAction::Title {
            url: "https://b.example/".into(),
            title: "B".into()
        })
    );
    assert_eq!(recorder.observe(&settle(None, Some("B"), false)), None);
}

#[test]
fn recorder_ignores_private_profile() {
    let manager = BrowserManager::new();
    session(&manager, "p1", Some(BrowserProfileId::Private));
    let recorder = HistoryRecorder::default();
    recorder.set_enabled(true);
    let state = manager
        .update_navigation_state(
            "p1",
            Some("https://private.example/".into()),
            Some("P".into()),
            Some(false),
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(recorder.observe(&state), None);
}

#[test]
fn suggest_urls_and_open_search_parsing() {
    let url = suggest_url("duckduckgo", "a b&c").unwrap();
    assert!(url.starts_with("https://duckduckgo.com/ac/?q=a+b%26c"));
    assert!(suggest_url("unknown", "x").is_none());
    assert_eq!(
        parse_open_search(br#"["rus",["rust","rust lang"," "]]"#, 5),
        Some(vec!["rust".to_string(), "rust lang".to_string()])
    );
    assert_eq!(parse_open_search(b"<html>", 5), None);
}

#[test]
fn a_version_1_bookmark_file_migrates_without_losing_anything() {
    let dir = tempfile::tempdir().unwrap();
    let path = BookmarkStore::default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"version":1,
            "folders":[{"id":"f1","name":"Work","parentId":"bar","position":0,"createdAt":100}],
            "bookmarks":[{"id":"b1","title":"Docs","url":"https://docs.example/","parentId":"f1","position":0,"createdAt":200}]}"#,
    )
    .unwrap();
    let (mut store, outcome) = BookmarkStore::open(&path);
    assert_eq!(outcome, LoadOutcome::Loaded);
    let tree = store.tree().clone();
    assert_eq!(
        (tree.folders[0].id.as_str(), tree.folders[0].updated_at),
        ("f1", 100)
    );
    assert_eq!(
        (tree.bookmarks[0].id.as_str(), tree.bookmarks[0].updated_at),
        ("b1", 200)
    );
    assert!(
        tree.bookmarks[0].device_id.is_empty(),
        "an old record belongs to this device"
    );
    assert!(tree.tombstones.is_empty());
    store.save().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["bookmarks"][0]["updatedAt"], 200);
    let (reopened, _) = BookmarkStore::open(&path);
    assert_eq!(reopened.tree().bookmarks, tree.bookmarks);
}

#[test]
fn bookmark_edits_stamp_updated_at_and_deletes_leave_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);
    let folder = store.create_folder("Work", BAR_ROOT).unwrap();
    let mark = store
        .add_bookmark("A", "https://a.example/", &folder.id)
        .unwrap();
    assert_eq!(mark.updated_at, mark.created_at);
    store.update(&mark.id, Some("A"), None).unwrap();
    let unchanged = store.tree().bookmarks[0].updated_at;
    assert_eq!(
        unchanged, mark.updated_at,
        "a no-op edit is not a change to sync"
    );
    store.delete(&folder.id).unwrap();
    let mut buried: Vec<&str> = store
        .tree()
        .tombstones
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    buried.sort_unstable();
    let mut expected = vec![folder.id.as_str(), mark.id.as_str()];
    expected.sort_unstable();
    assert_eq!(buried, expected);
}

#[test]
fn a_version_0_history_database_migrates_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE urls (id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE, title TEXT,
                 visit_count INTEGER NOT NULL DEFAULT 0, last_visited_at INTEGER NOT NULL);
             CREATE TABLE visits (id INTEGER PRIMARY KEY,
                 url_id INTEGER NOT NULL REFERENCES urls(id) ON DELETE CASCADE, visited_at INTEGER NOT NULL);
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO urls VALUES (1, 'https://old.example/', 'Old', 2, 5000);
             INSERT INTO visits (url_id, visited_at) VALUES (1, 4000), (1, 5000);",
        )
        .unwrap();
    }
    let store = HistoryStore::open(&path).unwrap();
    let exported = store.sync_export(0, 10).unwrap();
    assert_eq!(exported.len(), 1);
    let url = &exported[0];
    assert_eq!(url.guid, history_guid("https://old.example/"));
    assert_eq!(
        (url.title.as_deref(), url.visit_count, url.updated_at),
        (Some("Old"), 2, 5000)
    );
    assert_eq!(url.visits, vec![5000, 4000]);
    drop(store);
    // Opening again is a no-op: the version is recorded.
    let store = HistoryStore::open(&path).unwrap();
    assert_eq!(store.sync_export(0, 10).unwrap().len(), 1);
}

#[test]
fn history_deletes_and_clears_leave_sync_markers() {
    let mut store = HistoryStore::open_in_memory().unwrap();
    store
        .record_visit("https://a.example/", None, 1_000, false)
        .unwrap();
    store
        .record_visit("https://b.example/", None, 2_000, false)
        .unwrap();
    store.delete_url("https://a.example/").unwrap();
    let tombstone = store
        .sync_get(&history_guid("https://a.example/"))
        .unwrap()
        .unwrap();
    assert!(tombstone.deleted_at.is_some() && tombstone.visits.is_empty());
    store.clear_range(1_500, 2_500).unwrap();
    let ranges = store.cleared_ranges(0).unwrap();
    assert_eq!(ranges.len(), 1);
    assert_eq!((ranges[0].from, ranges[0].to), (1_500, 2_500));
    assert!(store
        .sync_get(&history_guid("https://b.example/"))
        .unwrap()
        .is_none());
    store.prune_sync_markers(i64::MAX).unwrap();
    assert!(store.cleared_ranges(0).unwrap().is_empty());
    assert!(store
        .sync_get(&history_guid("https://a.example/"))
        .unwrap()
        .is_none());
}

#[test]
fn bookmark_import_handles_nested_folders_duplicates_and_invalid_urls() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);
    let existing = store.create_folder("Work", BAR_ROOT).unwrap();
    store
        .add_bookmark("Existing", "https://existing.example/", &existing.id)
        .unwrap();

    let entries = vec![
        ImportedBookmark {
            title: "Existing dup".into(),
            url: "https://existing.example/".into(),
            folder_path: vec!["  Work  ".into()],
        },
        ImportedBookmark {
            title: "Same url in child".into(),
            url: "https://existing.example/".into(),
            folder_path: vec!["Work".into(), "Docs".into()],
        },
        ImportedBookmark {
            title: "Intra-batch dup".into(),
            url: "https://existing.example/".into(),
            folder_path: vec!["Work".into(), "Docs".into()],
        },
        ImportedBookmark {
            title: "Invalid js".into(),
            url: "javascript:alert(1)".into(),
            folder_path: vec!["Work".into()],
        },
        ImportedBookmark {
            title: "   ".into(),
            url: "https://untitled.example/".into(),
            folder_path: vec!["".into(), "  ".into()],
        },
    ];
    let added = store.import(BAR_ROOT, &entries).unwrap();
    assert_eq!(added, 2);
    assert_eq!(
        store.tree().folders.len(),
        2,
        "Work reused, Docs created once"
    );
    let untitled = store
        .tree()
        .bookmarks
        .iter()
        .find(|b| b.url == "https://untitled.example/")
        .expect("untitled bookmark added");
    assert_eq!(untitled.title, "https://untitled.example/");
    assert_eq!(untitled.parent_id, BAR_ROOT);
    assert_eq!(untitled.position, 1, "Work folder occupies bar position 0");
}

#[test]
fn bookmark_renumber_large_folder_preserves_order_and_stamps_only_changed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);
    let entries: Vec<ImportedBookmark> = (0..500)
        .map(|i| ImportedBookmark {
            title: format!("Site {i}"),
            url: format!("https://site-{i}.example/"),
            folder_path: Vec::new(),
        })
        .collect();
    assert_eq!(store.import(BAR_ROOT, &entries).unwrap(), 500);

    let last_id = store.children(BAR_ROOT).last().unwrap().0.clone();
    store.move_item(&last_id, BAR_ROOT, Some(0)).unwrap();
    let ordered = store.children(BAR_ROOT);
    assert_eq!(ordered.len(), 500);
    assert_eq!(ordered[0].0, last_id);
    for (idx, (id, _)) in ordered.iter().enumerate() {
        let mark = store.tree().bookmarks.iter().find(|b| &b.id == id).unwrap();
        assert_eq!(mark.position, idx as u32);
    }
}

#[test]
fn history_indexes_and_batched_import_handle_duplicates_and_invalid_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    let mut store = HistoryStore::open(&path).unwrap();

    // Verify additive indexes exist on disk.
    let inspect = rusqlite::Connection::open(&path).unwrap();
    let mut indexes: Vec<String> = inspect
        .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND name IN ('tombstones_by_guid', 'tombstones_by_deleted', 'visits_by_url_time')")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    indexes.sort();
    assert_eq!(
        indexes,
        vec![
            "tombstones_by_deleted",
            "tombstones_by_guid",
            "visits_by_url_time",
        ]
    );

    let batch = vec![
        ImportedVisit {
            url: "https://a.example/".into(),
            title: Some("A".into()),
            visited_at: 1_000,
            visit_count: 1,
        },
        ImportedVisit {
            url: "https://a.example/".into(),
            title: Some("A dup".into()),
            visited_at: 1_000,
            visit_count: 1,
        },
        ImportedVisit {
            url: "about:blank".into(),
            title: None,
            visited_at: 2_000,
            visit_count: 1,
        },
        ImportedVisit {
            url: "https://b.example/".into(),
            title: Some("Bad ts".into()),
            visited_at: 0,
            visit_count: 1,
        },
        ImportedVisit {
            url: "https://b.example/".into(),
            title: Some("B".into()),
            visited_at: 3_000,
            visit_count: 2,
        },
    ];
    assert_eq!(store.import_new(&batch).unwrap(), (2, 1));
    assert_eq!(store.import_new(&batch).unwrap(), (0, 3));
    assert_eq!(store.import(&batch).unwrap(), 3);

    store.delete_url("https://b.example/").unwrap();
    let live = store
        .sync_get(&history_guid("https://a.example/"))
        .unwrap()
        .expect("live entry");
    assert_eq!(live.url, "https://a.example/");
    assert!(!live.visits.is_empty());
    let dead = store
        .sync_get(&history_guid("https://b.example/"))
        .unwrap()
        .expect("tombstone entry");
    assert!(dead.deleted_at.is_some());
    assert_eq!(store.sync_export(0, 100).unwrap().len(), 2);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_bookmark_import_and_renumber() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);
    let n = 5_000usize;
    let entries: Vec<ImportedBookmark> = (0..n)
        .map(|i| ImportedBookmark {
            title: format!("Bookmark {i}"),
            url: format!("https://bench-{i}.example/page"),
            folder_path: vec![format!("Group {}", i % 20), format!("Sub {}", i % 5)],
        })
        .collect();

    let start = std::time::Instant::now();
    let added = store.import(BAR_ROOT, &entries).unwrap();
    let import_ms = start.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(added, n);
    println!("10WH_BENCH bookmark_import n={n} elapsed_ms={import_ms:.3}");

    // Populate a flat folder with 5,000 items to stress `renumber`.
    let flat_entries: Vec<ImportedBookmark> = (0..n)
        .map(|i| ImportedBookmark {
            title: format!("Flat {i}"),
            url: format!("https://flat-{i}.example/"),
            folder_path: Vec::new(),
        })
        .collect();
    store.import(OTHER_ROOT, &flat_entries).unwrap();
    let last_id = store.children(OTHER_ROOT).last().unwrap().0.clone();

    let start = std::time::Instant::now();
    store.move_item(&last_id, OTHER_ROOT, Some(0)).unwrap();
    let renumber_ms = start.elapsed().as_secs_f64() * 1_000.0;
    println!("10WH_BENCH bookmark_renumber n={n} elapsed_ms={renumber_ms:.3}");
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_history_import_and_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    let mut store = HistoryStore::open(&path).unwrap();
    let n = 5_000usize;
    let visits: Vec<ImportedVisit> = (0..n)
        .map(|i| ImportedVisit {
            url: format!("https://history-{i}.example/item"),
            title: Some(format!("Page {i}")),
            visited_at: 1_700_000_000_000 + i as i64 * 1_000,
            visit_count: 1,
        })
        .collect();

    let start = std::time::Instant::now();
    let (inserted, duplicates) = store.import_new(&visits).unwrap();
    let import_ms = start.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!((inserted, duplicates), (n, 0));
    println!("10WH_BENCH history_import_new n={n} elapsed_ms={import_ms:.3}");

    for i in 0..500 {
        store
            .delete_url(&format!("https://history-{i}.example/item"))
            .unwrap();
    }
    let guids: Vec<String> = (0..500)
        .map(|i| history_guid(&format!("https://history-{i}.example/item")))
        .collect();

    let start = std::time::Instant::now();
    let mut found = 0usize;
    for guid in &guids {
        if store.sync_get(guid).unwrap().is_some() {
            found += 1;
        }
    }
    let sync_get_ms = start.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(found, 500);
    println!("10WH_BENCH history_sync_get n=500 elapsed_ms={sync_get_ms:.3}");

    let start = std::time::Instant::now();
    let exported = store.sync_export(0, n).unwrap();
    let sync_export_ms = start.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(exported.len(), n);
    println!("10WH_BENCH history_sync_export n={n} elapsed_ms={sync_export_ms:.3}");
}

#[test]
fn bookmarks_save_writes_compact_json_and_rotates_backup_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let path = BookmarkStore::default_path(dir.path());
    let backup = path.with_file_name("bookmarks.json.bak");
    let (mut store, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::Fresh);
    store
        .add_bookmark("First", "https://first.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        !raw.contains('\n'),
        "saved bookmarks.json should use compact JSON without pretty-print newlines"
    );
    assert!(!backup.exists(), "first save has no prior copy to back up");

    // Second save rotates the first good copy into .bak atomically.
    store
        .add_bookmark("Second", "https://second.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();
    assert!(backup.exists(), "second save rotates previous copy to .bak");

    // External deletion of bookmarks.json before a subsequent save is tolerated cleanly.
    std::fs::remove_file(&path).unwrap();
    store
        .add_bookmark("Third", "https://third.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();
    let (reopened, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::Loaded);
    assert_eq!(reopened.tree().bookmarks.len(), 3);
}

#[test]
fn bookmarks_recovered_from_backup_does_not_overwrite_backup_with_corrupt_main() {
    let dir = tempfile::tempdir().unwrap();
    let path = BookmarkStore::default_path(dir.path());
    let backup = path.with_file_name("bookmarks.json.bak");
    let (mut store, _) = store_in(&dir);
    store
        .add_bookmark("GoodV1", "https://v1.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();
    store
        .add_bookmark("GoodV2", "https://v2.example/", BAR_ROOT)
        .unwrap();
    store.save().unwrap();

    // Corrupt main file so next open recovers GoodV1 from .bak.
    std::fs::write(&path, b"{corrupt").unwrap();
    let (mut recovered, outcome) = store_in(&dir);
    assert_eq!(outcome, LoadOutcome::RecoveredFromBackup);

    // First save after recovery must NOT rotate the corrupt main file over .bak.
    recovered
        .add_bookmark("AfterRecovery", "https://v3.example/", BAR_ROOT)
        .unwrap();
    recovered.save().unwrap();
    let backup_bytes = std::fs::read(&backup).unwrap();
    assert!(
        serde_json::from_slice::<serde_json::Value>(&backup_bytes).is_ok(),
        "backup must remain valid JSON and never be overwritten by the torn main file"
    );

    // Subsequent save now rotates the newly written valid main file into .bak.
    recovered
        .add_bookmark("Fourth", "https://v4.example/", BAR_ROOT)
        .unwrap();
    recovered.save().unwrap();
    let rotated_backup: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&backup).unwrap()).unwrap();
    assert_eq!(rotated_backup["bookmarks"].as_array().unwrap().len(), 2);
}

#[ignore = "10WH benchmark"]
#[test]
fn bench_10wh_bookmark_store_save() {
    use std::time::Instant;

    let dir_before = tempfile::tempdir().unwrap();
    let path_before = BookmarkStore::default_path(dir_before.path());
    let (mut store_before, _) = BookmarkStore::open(&path_before);
    for i in 0..10_000 {
        store_before
            .add_bookmark(
                &format!("Bookmark {i}"),
                &format!("https://example.com/item/{i}"),
                BAR_ROOT,
            )
            .unwrap();
    }
    store_before.save().unwrap();

    // BEFORE: to_vec_pretty + write temp + sync_all + read_tree(path) + fs::copy(.bak) + persist.
    let before_start = Instant::now();
    let pretty_bytes = serde_json::to_vec_pretty(store_before.tree()).unwrap();
    let parent_before = path_before.parent().unwrap();
    let mut temp = tempfile::NamedTempFile::new_in(parent_before).unwrap();
    std::io::Write::write_all(&mut temp, &pretty_bytes).unwrap();
    temp.as_file().sync_all().unwrap();
    let existing = std::fs::read(&path_before).unwrap();
    let _: super::bookmarks::BookmarkTree = serde_json::from_slice(&existing).unwrap();
    std::fs::copy(
        &path_before,
        path_before.with_file_name("bookmarks.json.bak"),
    )
    .unwrap();
    temp.persist(&path_before).unwrap();
    let before_ms = before_start.elapsed().as_secs_f64() * 1000.0;

    // AFTER: BookmarkStore::save (compact JSON + in-memory last-good atomic rename to .bak).
    let dir_after = tempfile::tempdir().unwrap();
    let path_after = BookmarkStore::default_path(dir_after.path());
    let (mut store_after, _) = BookmarkStore::open(&path_after);
    store_after.replace_tree(store_before.tree().clone());
    store_after.save().unwrap();
    let after_start = Instant::now();
    store_after.save().unwrap();
    let after_ms = after_start.elapsed().as_secs_f64() * 1000.0;
    let compact_bytes = std::fs::read(&path_after).unwrap().len();
    let speedup = before_ms / after_ms.max(0.001);
    println!(
        "10WH_BENCH bookmark_store_save before_ms={before_ms:.2} after_ms={after_ms:.2} speedup={speedup:.1}x pretty_bytes={} compact_bytes={compact_bytes}",
        pretty_bytes.len()
    );
    assert!(compact_bytes < pretty_bytes.len());
}

#[test]
fn a_version_1_history_database_migrates_to_v2_fts5_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE urls (
                 id INTEGER PRIMARY KEY,
                 url TEXT NOT NULL UNIQUE,
                 title TEXT,
                 visit_count INTEGER NOT NULL DEFAULT 0,
                 last_visited_at INTEGER NOT NULL,
                 guid TEXT,
                 updated_at INTEGER NOT NULL DEFAULT 0,
                 device_id TEXT NOT NULL DEFAULT ''
             );
             CREATE UNIQUE INDEX urls_by_guid ON urls(guid);
             CREATE TABLE visits (
                 id INTEGER PRIMARY KEY,
                 url_id INTEGER NOT NULL REFERENCES urls(id) ON DELETE CASCADE,
                 visited_at INTEGER NOT NULL
             );
             CREATE TABLE tombstones (
                 url TEXT PRIMARY KEY,
                 guid TEXT NOT NULL,
                 deleted_at INTEGER NOT NULL,
                 device_id TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE cleared_ranges (
                 id TEXT PRIMARY KEY,
                 from_ms INTEGER NOT NULL,
                 to_ms INTEGER NOT NULL,
                 created_at INTEGER NOT NULL,
                 device_id TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO urls (id, url, title, visit_count, last_visited_at, guid, updated_at, device_id)
             VALUES (1, 'https://legacy.example/rust', 'Legacy Rust Guide', 3, 5000, ?1, 5000, ''),
                    (2, 'https://nulltitle.example/docs', NULL, 1, 6000, ?2, 6000, ''),
                    (3, 'https://korean.example/doc', '한국어 아키텍처 문서', 2, 7000, ?3, 7000, '')",
            rusqlite::params![
                history_guid("https://legacy.example/rust"),
                history_guid("https://nulltitle.example/docs"),
                history_guid("https://korean.example/doc"),
            ],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO visits (url_id, visited_at) VALUES (1, 4000), (1, 5000), (2, 6000), (3, 7000);",
        )
        .unwrap();
    }

    let store = HistoryStore::open(&path).unwrap();
    assert_eq!(store.list("legacy guide", None, 10).unwrap().len(), 1);
    assert_eq!(store.list("nulltitle", None, 10).unwrap().len(), 1);
    assert_eq!(store.list("한국어", None, 10).unwrap().len(), 1);
    drop(store);

    // Verify schema version, indexes, and FTS5 integrity.
    let probe = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = probe
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let idx_count: i64 = probe
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('visits_by_url_time', 'urls_by_updated')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 2);
    probe
        .execute(
            "INSERT INTO urls_fts(urls_fts) VALUES('integrity-check')",
            [],
        )
        .unwrap();
    drop(probe);

    // Reopening is idempotent.
    let store = HistoryStore::open(&path).unwrap();
    assert_eq!(store.list("legacy", None, 10).unwrap().len(), 1);
}

#[test]
fn history_fts5_and_like_parity_special_chars_unicode_and_sync_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let path = HistoryStore::default_path(dir.path());
    let mut store = HistoryStore::open(&path).unwrap();

    let rows = [
        (
            "https://docs.example/rust-lang",
            Some("Rust \"Async\" Guide"),
            10_000,
        ),
        (
            "https://quote.example/it's-here",
            Some("It's a *wild* 100% under_score test"),
            20_000,
        ),
        (
            "https://kr.example/arch",
            Some("한국어 아키텍처 설계"),
            30_000,
        ),
        (
            "https://jp.example/guide",
            Some("日本語ドキュメント入門"),
            40_000,
        ),
        ("https://go.example/ab", Some("Go"), 50_000),
        ("https://notitle.example/plain", None, 60_000),
    ];
    for (url, title, ts) in rows {
        store.record_visit(url, title, ts, false).unwrap();
    }

    // 3+ char FTS5 queries: special chars, quotes, wildcards, LIKE metachars, Unicode, multi-term.
    assert_eq!(
        store.list("\"Async\"", None, 10).unwrap()[0].url,
        "https://docs.example/rust-lang"
    );
    assert_eq!(
        store
            .list("it's *wild* 100% under_score", None, 10)
            .unwrap()[0]
            .url,
        "https://quote.example/it's-here"
    );
    assert_eq!(
        store.list("한국어 아키텍처", None, 10).unwrap()[0].url,
        "https://kr.example/arch"
    );
    assert_eq!(
        store.list("한국어 설계", None, 10).unwrap()[0].url,
        "https://kr.example/arch"
    );
    assert_eq!(
        store.list("日本語", None, 10).unwrap()[0].url,
        "https://jp.example/guide"
    );
    // Case-insensitive match across URL and title.
    assert_eq!(
        store.list("RUST-LANG guide", None, 10).unwrap()[0].url,
        "https://docs.example/rust-lang"
    );
    // Pagination with `before` on FTS5 path.
    let all_example = store.list("example", None, 10).unwrap();
    assert_eq!(all_example.len(), 6);
    let paged = store.list("example", Some(40_000), 10).unwrap();
    assert_eq!(paged.len(), 3);
    assert_eq!(paged[0].last_visited_at, 30_000);

    // 1-2 char terms and mixed short+long terms fall back to LIKE cleanly.
    assert_eq!(
        store.list("go", None, 10).unwrap()[0].url,
        "https://go.example/ab"
    );
    assert_eq!(
        store.list("a 100%", None, 10).unwrap()[0].url,
        "https://quote.example/it's-here"
    );

    // Title update keeps FTS5 in sync (old title gone, new title searchable).
    store
        .update_title("https://docs.example/rust-lang", "Updated Ferryx Manual")
        .unwrap();
    assert!(store.list("\"Async\"", None, 10).unwrap().is_empty());
    assert_eq!(
        store.list("Ferryx Manual", None, 10).unwrap()[0].url,
        "https://docs.example/rust-lang"
    );

    // Delete keeps FTS5 in sync.
    assert!(store.delete_url("https://kr.example/arch").unwrap());
    assert!(store.list("한국어", None, 10).unwrap().is_empty());

    // clear_range keeps FTS5 in sync.
    assert_eq!(store.clear_range(35_000, 45_000).unwrap(), 1);
    assert!(store.list("日本語", None, 10).unwrap().is_empty());

    // clear_all keeps FTS5 empty and valid.
    store.clear_all().unwrap();
    assert!(store.list("example", None, 10).unwrap().is_empty());
    drop(store);

    let probe = rusqlite::Connection::open(&path).unwrap();
    probe
        .execute(
            "INSERT INTO urls_fts(urls_fts) VALUES('integrity-check')",
            [],
        )
        .unwrap();
}

#[test]
fn history_import_new_chunked_dedup_and_visits_per_url_trim_parity() {
    let mut store = HistoryStore::open_in_memory().unwrap();
    let base = 1_735_000_000_000i64;
    let mut visits = Vec::with_capacity(5_200);
    // 5,100 unique URLs (spans > 1 chunk of 5,000) plus 70 visits on one hot URL.
    for i in 0..5_100 {
        visits.push(ImportedVisit {
            url: format!("https://bulk-{}.example/page/{i}", i % 100),
            title: Some(format!("Bulk Page {i}")),
            visited_at: base - (i as i64) * 1_000,
            visit_count: 1,
        });
    }
    for j in 0..70 {
        visits.push(ImportedVisit {
            url: "https://hot.example/dashboard".into(),
            title: Some("Hot Dashboard".into()),
            visited_at: base + (j as i64) * 1_000,
            visit_count: 1,
        });
    }
    // Invalid rows that must be skipped without counting as inserted or duplicates.
    visits.push(ImportedVisit {
        url: "about:blank".into(),
        title: None,
        visited_at: base,
        visit_count: 1,
    });
    visits.push(ImportedVisit {
        url: "https://zero-ts.example/".into(),
        title: None,
        visited_at: 0,
        visit_count: 1,
    });

    let (inserted, duplicates) = store.import_new(&visits).unwrap();
    assert_eq!((inserted, duplicates), (5_170, 0));
    assert!(store.last_import_at().unwrap().is_some());

    // Hot URL has visit_count == 70 but visits trimmed to newest VISITS_PER_URL (50).
    let hot = store
        .sync_get(&history_guid("https://hot.example/dashboard"))
        .unwrap()
        .unwrap();
    assert_eq!(hot.visit_count, 70);
    assert_eq!(hot.visits.len(), super::history::VISITS_PER_URL as usize);
    assert_eq!(hot.visits[0], base + 69 * 1_000);
    assert_eq!(hot.visits[49], base + 20 * 1_000);

    // Re-importing the 5,100 unique URLs + the 50 retained hot visits detects all 5,150 as duplicates
    // (the 20 oldest hot visits were pruned past VISITS_PER_URL=50).
    let retained_visits: Vec<ImportedVisit> = visits
        .iter()
        .filter(|v| v.url != "https://hot.example/dashboard" || v.visited_at >= base + 20 * 1_000)
        .cloned()
        .collect();
    let (inserted2, duplicates2) = store.import_new(&retained_visits).unwrap();
    assert_eq!((inserted2, duplicates2), (0, 5_150));
}

#[test]
fn bookmark_import_preserves_nested_folders_positions_and_dedup_with_existing_tree() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = store_in(&dir);

    // Pre-existing tree with gaps/existing folders and bookmarks.
    let dev = store.create_folder("Dev", BAR_ROOT).unwrap();
    store
        .add_bookmark("Existing Rust", "https://rust-lang.org/", &dev.id)
        .unwrap();
    store
        .add_bookmark("Top Existing", "https://existing.example/", BAR_ROOT)
        .unwrap();

    let entries = vec![
        // Duplicate in existing folder -> skipped.
        ImportedBookmark {
            title: "Dup Rust".into(),
            url: "https://rust-lang.org/".into(),
            folder_path: vec![" Dev ".into()],
        },
        // Same URL in nested subfolder -> allowed!
        ImportedBookmark {
            title: "Nested Rust".into(),
            url: "https://rust-lang.org/".into(),
            folder_path: vec!["Dev".into(), "".into(), "Langs".into()],
        },
        // Duplicate within the same import batch -> skipped.
        ImportedBookmark {
            title: "Nested Rust 2".into(),
            url: "https://rust-lang.org/".into(),
            folder_path: vec!["Dev".into(), "Langs".into()],
        },
        // Empty title defaults to URL.
        ImportedBookmark {
            title: "   ".into(),
            url: "https://crates.io/".into(),
            folder_path: vec!["Dev".into(), "Langs".into()],
        },
        // Invalid URL -> skipped (after folder creation, preserving original semantics).
        ImportedBookmark {
            title: "Bad".into(),
            url: "javascript:void(0)".into(),
            folder_path: vec!["EmptyCreated".into()],
        },
    ];

    assert_eq!(store.import(BAR_ROOT, &entries).unwrap(), 2);
    // Folders: Dev (existing), Langs (under Dev), EmptyCreated (under BAR_ROOT).
    assert_eq!(store.tree().folders.len(), 3);
    assert_eq!(store.tree().bookmarks.len(), 4);

    // Verify BAR_ROOT child positions are strictly increasing without collisions:
    // Dev (0), Top Existing (1), EmptyCreated (2).
    let bar_children = store.children(BAR_ROOT);
    assert_eq!(bar_children.len(), 3);
    assert_eq!(bar_children[0], (dev.id.clone(), true));

    // Verify Dev children: Existing Rust (0), Langs (1).
    let dev_children = store.children(&dev.id);
    assert_eq!(dev_children.len(), 2);
    assert!(!dev_children[0].1);
    assert!(dev_children[1].1);
    let langs_id = &dev_children[1].0;

    // Verify Langs children: Nested Rust (0), crates.io (1) with fallback title.
    let langs_children = store.children(langs_id);
    assert_eq!(langs_children.len(), 2);
    let crates = store
        .tree()
        .bookmarks
        .iter()
        .find(|b| b.url == "https://crates.io/")
        .unwrap();
    assert_eq!(crates.title, "https://crates.io/");
    assert_eq!(crates.position, 1);
}

#[test]
fn sync_state_set_mirrors_batch_and_history_batched_delta_export() {
    use crate::browser::sync::state::SyncState;

    let dir = tempfile::tempdir().unwrap();
    let state = SyncState::open(&SyncState::default_path(dir.path())).unwrap();

    // Batch insert + cursor advance in one transaction.
    let batch: Vec<(String, String, i64, String)> = (0..1_200)
        .map(|i| {
            (
                "history".to_string(),
                format!("guid-{i:04}"),
                i as i64 + 1,
                format!("hash-{i:04}"),
            )
        })
        .collect();
    state.set_mirrors_batch(&batch, Some(42)).unwrap();
    assert_eq!(state.config().unwrap().cursor, 42);

    // Cursor never regresses; overwrites update version and hash.
    state
        .set_mirrors_batch(
            &[("history".into(), "guid-0000".into(), 99, "updated".into())],
            Some(10),
        )
        .unwrap();
    assert_eq!(state.config().unwrap().cursor, 42);

    let map = state.load_mirror_map("history").unwrap();
    assert_eq!(map.len(), 1_200);
    assert_eq!(map.get("guid-0000"), Some(&(99, "updated".to_string())));
    assert_eq!(
        map.get("guid-1199"),
        Some(&(1_200, "hash-1199".to_string()))
    );
    assert!(state.load_mirror_map("bookmarks").unwrap().is_empty());

    // HistoryStore batched visits (> 500 URLs) and delta export (`sync_export_updated_since`).
    let mut history = HistoryStore::open_in_memory().unwrap();
    let base = 1_735_000_000_000i64;
    let mut visits = Vec::new();
    for i in 0..650 {
        let url = format!("https://sync-{i}.example/");
        visits.push(ImportedVisit {
            url: url.clone(),
            title: Some(format!("Page {i}")),
            visited_at: base + (i as i64) * 1_000,
            visit_count: 1,
        });
        visits.push(ImportedVisit {
            url,
            title: None,
            visited_at: base + (i as i64) * 1_000 + 500,
            visit_count: 1,
        });
    }
    history.import(&visits).unwrap();

    let full = history.sync_export(0, 1_000).unwrap();
    assert_eq!(full.len(), 650);
    for item in &full {
        assert_eq!(item.visits.len(), 2);
        assert!(item.visits[0] > item.visits[1]);
    }

    // Delta export after the last visit returns 0 rows.
    let after_all = base + 700 * 1_000;
    assert!(history
        .sync_export_updated_since(0, after_all, 1_000)
        .unwrap()
        .is_empty());

    // Recording one new visit and deleting one old URL shows up in delta export.
    history
        .record_visit(
            "https://fresh-delta.example/",
            Some("Fresh"),
            after_all + 100,
            false,
        )
        .unwrap();
    history.delete_url("https://sync-0.example/").unwrap();
    let delta = history
        .sync_export_updated_since(0, after_all, 1_000)
        .unwrap();
    assert_eq!(delta.len(), 2);
    assert!(delta
        .iter()
        .any(|u| u.url == "https://fresh-delta.example/"));
    assert!(delta
        .iter()
        .any(|u| u.url == "https://sync-0.example/" && u.deleted_at.is_some()));
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_history_import_and_suggest() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = HistoryStore::open(&dir.path().join("history.sqlite")).unwrap();
    let base = 1_735_000_000_000i64;
    let visits: Vec<ImportedVisit> = (0..50_000)
        .map(|i| {
            let id = if i < 40_000 { i } else { i % 5_000 };
            ImportedVisit {
                url: format!("https://site-{}.example.com/org/repo/{id}", id % 500),
                title: Some(if id == 12_345 {
                    "Ferryx Rare Architecture Design Doc".into()
                } else if id % 20 == 0 {
                    format!("GitHub Repository #{id} - Documentation")
                } else {
                    format!("Page Title #{id} - Documentation")
                }),
                visited_at: base - (i as i64) * 1_000,
                visit_count: 1,
            }
        })
        .collect();

    let t10 = std::time::Instant::now();
    let (ins10, dup10) = store.import_new(&visits[..10_000]).unwrap();
    let dt10 = t10.elapsed();
    eprintln!("10WH_BENCH history_import_new_10k: {dt10:?} (ins={ins10}, dup={dup10})");

    let t50 = std::time::Instant::now();
    let (ins50, dup50) = store.import_new(&visits[10_000..]).unwrap();
    let dt50 = t50.elapsed();
    eprintln!("10WH_BENCH history_import_new_40k_more: {dt50:?} (ins={ins50}, dup={dup50})");

    let tr = std::time::Instant::now();
    let rare = store.suggest("ferryx rare", 20).unwrap();
    eprintln!(
        "10WH_BENCH history_suggest_rare: {:?} (hits={})",
        tr.elapsed(),
        rare.len()
    );
    assert_eq!(rare.len(), 1);

    let tc = std::time::Instant::now();
    let common = store.suggest("github", 20).unwrap();
    eprintln!(
        "10WH_BENCH history_suggest_common: {:?} (hits={})",
        tc.elapsed(),
        common.len()
    );
    assert_eq!(common.len(), 20);

    let tz = std::time::Instant::now();
    let miss = store.suggest("nonexistentxyz", 20).unwrap();
    eprintln!(
        "10WH_BENCH history_suggest_zero_hit: {:?} (hits={})",
        tz.elapsed(),
        miss.len()
    );
    assert!(miss.is_empty());
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_bookmark_import_20k() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = BookmarkStore::open(dir.path().join("bookmarks.json"));
    let entries: Vec<ImportedBookmark> = (0..20_000)
        .map(|i| ImportedBookmark {
            title: format!("Bookmark Title #{i}"),
            url: format!("https://site-{}.example.com/articles/page-{i}", i % 300),
            folder_path: vec![
                "Imported from Chrome".into(),
                format!("Category-{}", i % 25),
                format!("Sub-{}", i % 10),
            ],
        })
        .collect();
    let t0 = std::time::Instant::now();
    let added = store.import(BAR_ROOT, &entries).unwrap();
    eprintln!(
        "10WH_BENCH bookmark_import_20k: {:?} (added={added}, folders={})",
        t0.elapsed(),
        store.tree().folders.len()
    );
    assert_eq!(added, 20_000);
}

#[test]
#[ignore = "10WH benchmark"]
fn bench_10wh_sync_export_5k_and_set_mirrors_batch_2k() {
    use crate::browser::sync::state::SyncState;

    let dir = tempfile::tempdir().unwrap();
    let mut hist = HistoryStore::open(&dir.path().join("history.sqlite")).unwrap();
    let base = 1_735_000_000_000i64;
    let visits: Vec<ImportedVisit> = (0..5_000)
        .flat_map(|i| {
            (0..5).map(move |v| ImportedVisit {
                url: format!("https://site-{}.example.com/path/{i}", i % 200),
                title: Some(format!("Title {i}")),
                visited_at: base - (i as i64) * 10_000 - (v as i64) * 100,
                visit_count: 1,
            })
        })
        .collect();
    hist.import_once("seed", "1", &visits).unwrap();

    let t0 = std::time::Instant::now();
    let exported = hist.sync_export(0, 5_000).unwrap();
    eprintln!(
        "10WH_BENCH history_sync_export_5k: {:?} (rows={})",
        t0.elapsed(),
        exported.len()
    );
    assert_eq!(exported.len(), 5_000);

    let t_delta = std::time::Instant::now();
    let delta = hist.sync_export_updated_since(0, base + 1, 5_000).unwrap();
    eprintln!(
        "10WH_BENCH history_sync_export_delta_0: {:?} (rows={})",
        t_delta.elapsed(),
        delta.len()
    );
    assert!(delta.is_empty());

    let state = SyncState::open(&dir.path().join("state.sqlite")).unwrap();
    let batch: Vec<(String, String, i64, String)> = (0..2_000)
        .map(|i| {
            (
                "history".to_string(),
                format!("guid-{i:08}"),
                1,
                "abcd".to_string(),
            )
        })
        .collect();
    let t1 = std::time::Instant::now();
    state.set_mirrors_batch(&batch, Some(2_000)).unwrap();
    eprintln!("10WH_BENCH sync_set_mirrors_batch_2k: {:?}", t1.elapsed());

    let t2 = std::time::Instant::now();
    let loaded = state.load_mirror_map("history").unwrap();
    eprintln!(
        "10WH_BENCH sync_load_mirror_map_2k: {:?} (rows={})",
        t2.elapsed(),
        loaded.len()
    );
    assert_eq!(loaded.len(), 2_000);
}
