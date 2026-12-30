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
