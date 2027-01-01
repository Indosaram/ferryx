//! The durable continuity files. Concurrency is ordered by channels, never by timing.
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneContinuityStore, PaneKind, PaneProcess, PaneRecord, PaneState,
    PaneStoreError, PANE_LAYOUTS_FILE_NAME, PANE_RECORDS_FILE_NAME, WORKSPACE_VIEWS_FILE_NAME,
};
use ferryx_daemon::daemon::protocol::PaneContinuityState;
use ferryx_daemon::remote::machine_protocol::{SharedLayout, SharedPane, SharedTab};
use std::{convert::Infallible, path::Path, sync::mpsc, time::Duration};

const BOUND: Duration = Duration::from_secs(10);

fn record(session_id: &str) -> PaneRecord {
    PaneRecord {
        session_id: session_id.into(),
        workspace_id: "ws".into(),
        worktree: None,
        cwd: "/work".into(),
        cols: 80,
        rows: 24,
        kind: PaneKind::Shell,
        agent_type: None,
        provider_session: None,
        agent_ended_at_ms: None,
        remove_panes: false,
        tab: None,
        unclaimed: false,
        awaited_since_ms: None,
        account_id: None,
        client_request_id: format!("request-{session_id}"),
        processes: vec![PaneProcess {
            pid: 42,
            start_time: Some(7),
        }],
        state: PaneState::Running,
        continuity: PaneContinuity {
            state: PaneContinuityState::Interrupted,
            reason: Some("test".into()),
        },
        attempts: 1,
        last_attempt_at_ms: Some(5),
        replacement_id: None,
        recovered_from: Some("old".into()),
        exit_code: None,
        reason: None,
        updated_at_ms: 9,
        shell: None,
    }
}

fn layout(revision: u64) -> SharedLayout {
    SharedLayout {
        workspace_id: "ws".into(),
        worktree_key: Some("main".into()),
        revision,
        start_id: None,
        tabs: vec![SharedTab {
            content: None,
            id: "tab".into(),
            kind: "terminal".into(),
            label: "tab".into(),
            pinned: false,
            custom_label: None,
            unpinned: false,
            pane_tree: Some(SharedPane::leaf("leaf", "session")),
        }],
    }
}

pub(super) fn put_record(
    store: &PaneContinuityStore,
    session_id: &str,
) -> Result<(), PaneStoreError> {
    store
        .update_records_blocking(|file| {
            file.records.insert(session_id.into(), record(session_id));
            Ok::<_, Infallible>(())
        })
        .map(|applied| applied.expect("the change cannot be refused"))
}

pub(super) fn put_layout(store: &PaneContinuityStore, revision: u64) -> Result<(), PaneStoreError> {
    store
        .update_layouts_blocking(|file| {
            file.layouts = vec![layout(revision)];
            Ok::<_, Infallible>(())
        })
        .map(|applied| applied.expect("the change cannot be refused"))
}

fn quarantined(directory: &Path, name: &str) -> Vec<Vec<u8>> {
    let prefix = format!("{name}.corrupt-");
    std::fs::read_dir(directory)
        .expect("list store directory")
        .map(|entry| entry.expect("directory entry"))
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| std::fs::read(entry.path()).expect("read quarantined file"))
        .collect()
}

#[tokio::test]
async fn both_files_round_trip_through_a_new_store() {
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    store
        .update_records(|file| {
            file.header.daemon_epoch = 3;
            file.header.stopping = true;
            file.header.stopping_at_ms = Some(4);
            file.header.remote_sessions_digest = Some("digest".into());
            file.header.remote_sessions_mtime_ms = Some(5);
            file.header.draining_predecessors = vec![PaneProcess {
                pid: 1,
                start_time: None,
            }];
            file.records.insert("a".into(), record("a"));
            Ok::<_, Infallible>(())
        })
        .await
        .expect("records written")
        .expect("accepted");
    store
        .update_layouts(|file| {
            file.layouts.push(layout(3));
            Ok::<_, Infallible>(())
        })
        .await
        .expect("layouts written")
        .expect("accepted");

    let reloaded = PaneContinuityStore::load(directory.path());
    assert_eq!(reloaded.records(), store.records());
    assert_eq!(reloaded.layouts(), store.layouts());
    assert_eq!(reloaded.records().records["a"], record("a"));
    assert_eq!(reloaded.layouts().layouts, vec![layout(3)]);
}

#[test]
fn unknown_extra_fields_are_accepted() {
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    put_record(&store, "a").expect("records written");
    put_layout(&store, 2).expect("layouts written");
    for name in [PANE_RECORDS_FILE_NAME, PANE_LAYOUTS_FILE_NAME] {
        let path = directory.path().join(name);
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("decode");
        value["addedLater"] = serde_json::json!({ "any": 1 });
        if name == PANE_RECORDS_FILE_NAME {
            value["header"]["addedLater"] = serde_json::json!(true);
            value["records"]["a"]["addedLater"] = serde_json::json!("x");
        }
        std::fs::write(&path, serde_json::to_vec(&value).expect("encode")).expect("write");
    }

    let reloaded = PaneContinuityStore::load(directory.path());
    assert_eq!(reloaded.records(), store.records());
    assert_eq!(reloaded.layouts(), store.layouts());
    assert!(quarantined(directory.path(), PANE_RECORDS_FILE_NAME).is_empty());
    assert!(quarantined(directory.path(), PANE_LAYOUTS_FILE_NAME).is_empty());
}

#[tokio::test]
async fn one_bad_record_is_set_aside_and_the_others_are_kept() {
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    store
        .update_records(move |file| {
            file.records.insert("good".into(), record("good"));
            Ok::<_, std::convert::Infallible>(())
        })
        .await
        .expect("write records")
        .expect("accepted");
    let path = directory.path().join(PANE_RECORDS_FILE_NAME);
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("records file")).expect("json");
    file["records"]["bad"] = serde_json::json!({ "sessionId": 7 });
    let damaged = serde_json::to_vec(&file).expect("json");
    std::fs::write(&path, &damaged).expect("damage one record");

    // A replacement that cannot be written leaves the original for the next start.
    let blocker = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::create_dir(&blocker).expect("block the replacement");
    let records = PaneContinuityStore::load(directory.path()).records();
    assert_eq!(records.records.keys().collect::<Vec<_>>(), ["good"]);
    assert_eq!(std::fs::read(&path).expect("original"), damaged);
    std::fs::remove_dir(&blocker).expect("unblock the replacement");

    for _ in 0..2 {
        let records = PaneContinuityStore::load(directory.path()).records();
        assert_eq!(records.records.keys().collect::<Vec<_>>(), ["good"]);
    }

    // One copy per attempt; two within a millisecond share a name.
    let aside = quarantined(directory.path(), PANE_RECORDS_FILE_NAME);
    assert!((1..=2).contains(&aside.len()), "{}", aside.len());
    assert!(aside.iter().all(|copy| *copy == damaged));
}

#[test]
fn a_corrupt_file_is_quarantined_and_treated_as_empty() {
    let directory = tempfile::tempdir().expect("store directory");
    let truncated: &[u8] = b"{\"header\":{\"schemaVersion\":1},\"records\":{";
    let unsupported: &[u8] = b"{\"schemaVersion\":2,\"layouts\":[]}";
    std::fs::write(directory.path().join(PANE_RECORDS_FILE_NAME), truncated).expect("write");
    std::fs::write(directory.path().join(PANE_LAYOUTS_FILE_NAME), unsupported).expect("write");

    let store = PaneContinuityStore::load(directory.path());

    assert!(store.records().records.is_empty());
    assert!(store.layouts().layouts.is_empty());
    assert!(!directory.path().join(PANE_RECORDS_FILE_NAME).exists());
    assert!(!directory.path().join(PANE_LAYOUTS_FILE_NAME).exists());
    assert_eq!(
        quarantined(directory.path(), PANE_RECORDS_FILE_NAME),
        vec![truncated.to_vec()]
    );
    assert_eq!(
        quarantined(directory.path(), PANE_LAYOUTS_FILE_NAME),
        vec![unsupported.to_vec()]
    );
    put_record(&store, "a").expect("the store stays writable");
}

#[cfg(unix)]
#[test]
fn written_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    put_record(&store, "a").expect("records written");
    put_layout(&store, 1).expect("layouts written");
    store
        .update_views_blocking(|file| {
            let view = serde_json::from_value(serde_json::json!({
                "workspaceId": "ws", "revision": 1, "worktreeOrder": [], "marks": [],
            }));
            file.views.insert("ws".into(), view.expect("view"));
            Ok::<_, Infallible>(())
        })
        .expect("views written")
        .expect("accepted");
    for name in [
        PANE_RECORDS_FILE_NAME,
        PANE_LAYOUTS_FILE_NAME,
        WORKSPACE_VIEWS_FILE_NAME,
    ] {
        let mode = std::fs::metadata(directory.path().join(name))
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

#[test]
fn two_concurrent_writes_leave_the_later_one_on_disk() {
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    std::thread::scope(|scope| {
        let shared = &store;
        // Moved in: a receiver cannot be shared between threads.
        let first = scope.spawn(move || {
            shared.update_layouts_blocking(|file| {
                file.layouts = vec![layout(1)];
                entered_tx.send(()).expect("report entry");
                release_rx.recv_timeout(BOUND).expect("release");
                Ok::<_, Infallible>(())
            })
        });
        entered_rx
            .recv_timeout(BOUND)
            .expect("first writer entered");
        // A reader does not wait for the writer, and sees nothing uncommitted.
        assert!(store.layouts().layouts.is_empty());
        let second = scope.spawn(|| {
            store.update_layouts_blocking(|file| {
                let seen = file.layouts.first().map(|layout| layout.revision);
                file.layouts = vec![layout(2)];
                Ok::<_, Infallible>(seen)
            })
        });
        release_tx.send(()).expect("release first writer");
        first
            .join()
            .expect("first writer")
            .expect("first write")
            .expect("accepted");
        let seen = second
            .join()
            .expect("second writer")
            .expect("second write")
            .expect("accepted");
        assert_eq!(
            seen,
            Some(1),
            "the later write compares with the earlier one"
        );
    });

    assert_eq!(store.layouts().layouts, vec![layout(2)]);
    assert_eq!(
        PaneContinuityStore::load(directory.path())
            .layouts()
            .layouts,
        vec![layout(2)]
    );
}

#[test]
fn a_refused_change_writes_nothing() {
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    put_layout(&store, 1).expect("layouts written");
    let path = directory.path().join(PANE_LAYOUTS_FILE_NAME);
    let before = std::fs::read(&path).expect("read");

    let refused = store
        .update_layouts_blocking(|file| {
            file.layouts.clear();
            Err::<(), _>("stale revision")
        })
        .expect("nothing to write");

    assert_eq!(refused, Err("stale revision"));
    assert_eq!(store.layouts().layouts, vec![layout(1)]);
    assert_eq!(std::fs::read(&path).expect("read"), before);
}

#[test]
fn a_failed_write_is_typed_and_keeps_the_previous_file_and_state() {
    let directory = tempfile::tempdir().expect("store directory");
    let store = PaneContinuityStore::load(directory.path());
    put_record(&store, "a").expect("records written");
    let path = directory.path().join(PANE_RECORDS_FILE_NAME);
    let before = std::fs::read(&path).expect("read");
    let committed = store.records();
    // The writer restores the directory's own mode, so a directory squatting on the staging
    // path is what makes the write fail, for any user on any platform.
    let staging = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::create_dir(&staging).expect("block the staging path");

    let error = put_record(&store, "b").expect_err("the write cannot succeed");

    assert!(
        matches!(&error, PaneStoreError::Write { path: failed, .. } if *failed == path),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).expect("read"), before);
    assert_eq!(store.records(), committed);
    std::fs::remove_dir(&staging).expect("unblock");
    put_record(&store, "c").expect("a later write succeeds");
    let records = PaneContinuityStore::load(directory.path()).records();
    assert_eq!(records.records.keys().collect::<Vec<_>>(), ["a", "c"]);
}

#[test]
fn leftover_temp_files_from_interrupted_writes_are_ignored() {
    let directory = tempfile::tempdir().expect("store directory");
    put_record(&PaneContinuityStore::load(directory.path()), "a").expect("records written");
    let path = directory.path().join(PANE_RECORDS_FILE_NAME);
    for owner in [std::process::id(), 1] {
        std::fs::write(path.with_extension(format!("tmp.{owner}")), b"{\"hea").expect("leftover");
    }

    let store = PaneContinuityStore::load(directory.path());
    assert_eq!(store.records().records.keys().collect::<Vec<_>>(), ["a"]);
    put_record(&store, "b").expect("a leftover does not block writes");

    let records = PaneContinuityStore::load(directory.path()).records();
    assert_eq!(records.records.keys().collect::<Vec<_>>(), ["a", "b"]);
}

#[tokio::test]
async fn reload_reads_what_another_writer_committed() {
    let directory = tempfile::tempdir().expect("store directory");
    let successor = PaneContinuityStore::load(directory.path());
    let predecessor = PaneContinuityStore::load(directory.path());
    predecessor
        .update_records(|file| {
            file.records.insert("a".into(), record("a"));
            Ok::<_, Infallible>(())
        })
        .await
        .expect("records written")
        .expect("accepted");

    successor.reload().await.expect("reload");

    assert_eq!(successor.records(), predecessor.records());
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn the_daemon_keeps_the_store_beside_remote_sessions() {
    let server = ferryx_daemon::daemon::server::DaemonServer::new_with_paths(None, None);
    let service = server.session_service();
    service
        .pane_continuity
        .update_records(|file| {
            file.records.insert("a".into(), record("a"));
            Ok::<_, Infallible>(())
        })
        .await
        .expect("records written")
        .expect("accepted");

    assert!(service
        .remote_sessions_path
        .with_file_name(PANE_RECORDS_FILE_NAME)
        .is_file());
}

#[tokio::test]
async fn reload_skips_reparse_when_files_unchanged_and_reloads_when_modified() {
    let directory = tempfile::tempdir().expect("store directory");
    let writer = PaneContinuityStore::load(directory.path());
    writer
        .update_records(|file| {
            file.records.insert("pane-1".into(), record("pane-1"));
            Ok::<_, Infallible>(())
        })
        .await
        .expect("records written")
        .expect("accepted");

    let cold = PaneContinuityStore::load(directory.path());
    let before_records = cold.records();
    let before_layouts = cold.layouts();
    let before_views = cold.views();

    // Cold boot reload immediately after load with unchanged files must skip re-parsing.
    cold.reload().await.expect("unchanged reload");
    assert!(
        std::sync::Arc::ptr_eq(&before_records, &cold.records()),
        "unchanged records file should not be re-parsed on reload"
    );
    assert!(
        std::sync::Arc::ptr_eq(&before_layouts, &cold.layouts()),
        "unchanged layouts file should not be re-parsed on reload"
    );
    assert!(
        std::sync::Arc::ptr_eq(&before_views, &cold.views()),
        "unchanged views file should not be re-parsed on reload"
    );

    // Once another writer mutates disk, reload must detect the change and load the new state.
    writer
        .update_records(|file| {
            file.records.insert("pane-2".into(), record("pane-2"));
            Ok::<_, Infallible>(())
        })
        .await
        .expect("second write")
        .expect("accepted");

    cold.reload().await.expect("changed reload");
    assert!(
        !std::sync::Arc::ptr_eq(&before_records, &cold.records()),
        "modified records file must be re-parsed on reload"
    );
    assert!(cold.records().records.contains_key("pane-2"));
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_pane_continuity_2000_pane_cold_load_and_reload() {
    let directory = tempfile::tempdir().expect("store directory");
    let seed = PaneContinuityStore::load(directory.path());
    seed.update_records(|file| {
        for i in 0..2000 {
            let id = format!("pane-{i:04}");
            file.records.insert(id.clone(), record(&id));
        }
        Ok::<_, Infallible>(())
    })
    .await
    .expect("seed 2000 panes")
    .expect("accepted");

    let t_load = std::time::Instant::now();
    let store = PaneContinuityStore::load(directory.path());
    let load_elapsed = t_load.elapsed();
    let before = store.records();
    assert_eq!(before.records.len(), 2000);

    let t_reload = std::time::Instant::now();
    store.reload().await.expect("cold reload");
    let reload_elapsed = t_reload.elapsed();
    assert!(std::sync::Arc::ptr_eq(&before, &store.records()));

    println!(
        "10WH_BENCH pane_continuity_cold_reload panes=2000 load_ms={:.3} reload_ms={:.3}",
        load_elapsed.as_secs_f64() * 1000.0,
        reload_elapsed.as_secs_f64() * 1000.0
    );
}
