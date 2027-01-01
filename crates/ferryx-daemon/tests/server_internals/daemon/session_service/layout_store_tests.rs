//! Layout store behavior: revisions, stale-base conflict, per-workspace isolation and the
//! long-poll wake path. No wall-clock sleeps: the waiter is registered before the write, so the
//! only ordering the test relies on is that its own write happens after it subscribed.
use super::{LayoutPutError, SpawnRequestFingerprint, StoredSessionMeta, MAX_LAYOUT_BUCKETS};
use crate::daemon::server::DaemonServer;
use crate::remote::machine_protocol::{
    SharedLayout, SharedPane, SharedPaneDirection, SharedTab, SharedTabContent,
};
use crate::test_support::LayoutNews;
use ferryx_daemon::daemon::handover::CommitFault;
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneContinuityStore, PaneKind, PaneRecord, PaneState, PANE_LAYOUTS_FILE_NAME,
};
use std::{path::Path, time::Duration};

fn service() -> crate::daemon::server::DaemonServer {
    crate::daemon::server::DaemonServer::new_with_paths(None, None)
}

fn tab(id: &str, session: &str) -> SharedTab {
    SharedTab {
        content: None,
        id: id.into(),
        kind: "terminal".into(),
        label: id.into(),
        pinned: false,
        custom_label: None,
        unpinned: false,
        pane_tree: Some(SharedPane::leaf(format!("leaf-{id}"), session)),
    }
}

fn split_tab(id: &str) -> SharedTab {
    SharedTab {
        content: None,
        id: id.into(),
        kind: "terminal".into(),
        label: id.into(),
        pinned: true,
        custom_label: None,
        unpinned: false,
        pane_tree: Some(SharedPane::Split {
            direction: SharedPaneDirection::Horizontal,
            ratio: 0.5,
            first: Box::new(SharedPane::leaf(format!("leaf-{id}-a"), "session-a")),
            second: Box::new(SharedPane::leaf(format!("leaf-{id}-b"), "session-b")),
        }),
    }
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn layout_store_starts_empty_at_revision_zero() {
    let service = service().session_service;
    let layout = service.layout("ws-unknown");
    assert_eq!(layout.workspace_id, "ws-unknown");
    assert_eq!(layout.revision, 0);
    assert!(layout.tabs.is_empty());
    // Reading does not create the document: a first publish still writes revision 1.
    let stored = service
        .put_layout("ws-unknown", 0, vec![tab("t1", "s1")])
        .await
        .expect("revision 0 is the empty document's revision");
    assert_eq!(stored.revision, 1);
}

fn changes_leaf(leaf_id: &str) -> SharedPane {
    SharedPane::Leaf {
        leaf_id: leaf_id.into(),
        backend_session_id: String::new(),
        pane_kind: Some("changes".into()),
        browser_id: None,
        url: None,
        file_rel_path: None,
        dag_run_id: None,
        host_id: None,
        agent_type: None,
        provider_session: None,
    }
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn layout_store_drops_retired_changes_panes_instead_of_rejecting_them() {
    use super::validate_layout_tabs;
    let service = service().session_service;
    let mut mixed = split_tab("t1");
    if let Some(SharedPane::Split { second, .. }) = mixed.pane_tree.as_mut() {
        **second = changes_leaf("leaf-changes");
    }
    let only_changes = SharedTab {
        content: None,
        pane_tree: Some(changes_leaf("leaf-only")),
        ..tab("t2", "")
    };
    let changes_tab = SharedTab {
        content: None,
        kind: "changes".into(),
        pane_tree: None,
        ..tab("t3", "")
    };
    let tabs = vec![mixed, only_changes, changes_tab, tab("t4", "s4")];
    // An older publisher's document is still valid input.
    assert!(validate_layout_tabs(&tabs));
    let stored = service
        .put_layout("ws", 0, tabs)
        .await
        .expect("a changes pane is not a refusal");
    assert_eq!(stored.revision, 1);
    let ids: Vec<&str> = stored.tabs.iter().map(|tab| tab.id.as_str()).collect();
    assert_eq!(
        ids,
        ["t1", "t4"],
        "the Changes tab and the tab left empty are dropped"
    );
    // The split collapses to the sibling of the cut Changes leaf.
    assert_eq!(
        stored.tabs[0].pane_tree,
        Some(SharedPane::leaf("leaf-t1-a", "session-a"))
    );
    assert_eq!(stored.tabs[1], tab("t4", "s4"));
    assert_eq!(service.layout("ws"), stored);
}

#[tokio::test]
async fn layout_store_keeps_a_given_tab_name_that_an_older_client_leaves_out() {
    let service = service().session_service;
    let named = |name: Option<&str>| SharedTab {
        custom_label: name.map(str::to_owned),
        unpinned: false,
        ..tab("t1", "s1")
    };
    let mut revision = 0;
    for (sent, stored) in [
        (Some("logs"), Some("logs")),
        (None, Some("logs")),
        (Some(""), Some("")),
        (None, Some("")),
    ] {
        let layout = service
            .put_layout("ws", revision, vec![named(sent), tab("t2", "s2")])
            .await
            .expect("publish");
        assert_eq!(layout.tabs, [named(stored), tab("t2", "s2")]);
        revision = layout.revision;
    }
    // An older client writes no such field, and a reader of its own document gets none.
    let old = serde_json::json!({
        "id": "t1", "kind": "terminal", "label": "t1", "pinned": false, "paneTree": null,
    });
    let read: SharedTab = serde_json::from_value(old).expect("an older tab");
    assert_eq!(read.custom_label, None);
    let written = serde_json::to_value(&read).expect("json");
    assert_eq!(written.get("customLabel"), None);
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn layout_store_put_bumps_revision() {
    let service = service().session_service;
    let first = service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("first publish");
    assert_eq!((first.revision, first.tabs.len()), (1, 1));
    let second = service
        .put_layout("ws", 1, vec![tab("t1", "s1"), split_tab("t2")])
        .await
        .expect("second publish");
    assert_eq!(second.revision, 2);
    assert_eq!(second.tabs.len(), 2);
    // The nested split survives the round trip unchanged.
    assert_eq!(second.tabs[1], split_tab("t2"));
    assert_eq!(service.layout("ws"), second);
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn layout_store_put_with_stale_base_conflicts_and_keeps_current() {
    let service = service().session_service;
    service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("first publish");
    let LayoutPutError::Conflict(conflict) = service
        .put_layout("ws", 0, vec![tab("t9", "s9")])
        .await
        .expect_err("base 0 is stale once revision 1 exists")
    else {
        panic!("a stale base is a conflict");
    };
    assert_eq!(conflict.revision, 1);
    assert_eq!(conflict.tabs, vec![tab("t1", "s1")]);
    // The rejected write left the stored document untouched.
    assert_eq!(service.layout("ws"), conflict);
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn layout_store_isolates_workspaces() {
    let service = service().session_service;
    service
        .put_layout("a", 0, vec![tab("a1", "s1")])
        .await
        .expect("a");
    service
        .put_layout("b", 0, vec![tab("b1", "s2")])
        .await
        .expect("b");
    assert_eq!(service.layout("a").tabs, vec![tab("a1", "s1")]);
    assert_eq!(service.layout("b").tabs, vec![tab("b1", "s2")]);
    // A write to one workspace does not advance the other's revision.
    service
        .put_layout("a", 1, vec![tab("a2", "s3")])
        .await
        .expect("a2");
    assert_eq!(service.layout("b").revision, 1);
}

#[tokio::test]
async fn layout_store_long_poll_wakes_on_put() {
    use futures_util::FutureExt;
    let service = service().session_service;
    let mut waiter = Box::pin(service.wait_layout("ws", 0, Duration::from_secs(30)));
    // The first poll subscribes and then parks: the loop only re-reads once the change signal
    // fires, so a `None` here is proof the poll is parked and not spinning on a stale read.
    assert!(
        waiter.as_mut().now_or_never().is_none(),
        "a poll with nothing published must park, not answer"
    );
    service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("publish wakes the poll");
    let layout = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the parked poll answers once the write lands");
    assert_eq!(layout.revision, 1);
}

#[tokio::test]
async fn layout_store_long_poll_answers_at_once_when_already_ahead() {
    let service = service().session_service;
    service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("publish");
    let layout = service.wait_layout("ws", 0, Duration::from_secs(30)).await;
    assert_eq!(layout.revision, 1);
}

#[tokio::test]
async fn layout_store_long_poll_times_out_with_the_stored_document() {
    let service = service().session_service;
    service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("publish");
    // Waiting on the current revision with no writer must end at the timeout, not park forever.
    let layout = service
        .wait_layout("ws", 1, Duration::from_millis(20))
        .await;
    assert_eq!(layout.revision, 1);
}

#[tokio::test]
async fn layout_store_forgets_document_when_workspace_unregisters() {
    let service = service().session_service;
    service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("publish");
    service.forget_layout("ws").await.expect("forgotten");
    let layout = service.layout("ws");
    assert_eq!(layout.revision, 0);
    assert!(layout.tabs.is_empty());
    // A forgotten workspace accepts a fresh revision-0 publish again.
    assert!(service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .is_ok());
}

fn many_layouts(count: usize) -> Vec<SharedLayout> {
    (0..count)
        .map(|index| SharedLayout {
            workspace_id: format!("ws-{index}"),
            worktree_key: None,
            revision: 1,
            start_id: None,
            tabs: vec![],
        })
        .collect()
}

#[tokio::test]
async fn layout_start_id_is_new_for_each_start_of_a_document_and_stays_until_then() {
    let service = service().session_service;
    assert_eq!(service.layout("ws").start_id, None);
    let first = service.put_layout("ws", 0, vec![]).await.unwrap();
    assert!(first.start_id.is_some());
    assert_eq!(service.layout("ws"), first);
    let next = service.put_layout("ws", 1, vec![]).await.unwrap();
    assert_eq!((next.revision, &next.start_id), (2, &first.start_id));

    service.forget_layout("ws").await.unwrap();
    let again = service.put_layout("ws", 0, vec![]).await.unwrap();
    assert!(again.start_id.is_some() && again.start_id != first.start_id);
    // The same revision, of the document that is gone.
    let stale = service.put_layout_for("ws", None, &first, vec![tab("t", "s")]);
    assert_eq!(stale.await, Err(LayoutPutError::Conflict(again.clone())));
    let known = service.put_layout_for("ws", None, &again, vec![]);
    assert_eq!(known.await.unwrap().revision, 2);

    // Dropped for lack of room, and begun again.
    for index in 0..MAX_LAYOUT_BUCKETS {
        let name = format!("other-{index}");
        service.put_layout(&name, 0, vec![]).await.unwrap();
    }
    assert_eq!(service.layout("ws").start_id, None);
    let third = service.put_layout("ws", 0, vec![]).await.unwrap();
    assert!(third.start_id.is_some() && third.start_id != again.start_id);
}

#[tokio::test]
async fn layout_start_id_is_not_given_to_a_document_an_older_daemon_started() {
    let service = service().session_service;
    service
        .pane_continuity
        .update_layouts_blocking(|file| {
            file.layouts = many_layouts(1);
            Ok::<_, std::convert::Infallible>(())
        })
        .unwrap()
        .unwrap();
    let next = service.put_layout("ws-0", 1, vec![]).await.unwrap();
    assert_eq!((next.revision, next.start_id), (2, None));
}

#[tokio::test]
async fn layout_long_poll_answers_when_its_document_begins_again_at_the_same_revision() {
    use futures_util::FutureExt;
    let service = service().session_service;
    service.put_layout("ws", 0, vec![]).await.unwrap();
    let mut waiter = Box::pin(service.wait_layout("ws", 1, Duration::from_secs(600)));
    assert!(waiter.as_mut().now_or_never().is_none());
    // Nothing polls the waiter between the two writes, so it never sees revision 0.
    service.forget_layout("ws").await.unwrap();
    let again = service.put_layout("ws", 0, vec![]).await.unwrap();
    let heard = tokio::time::timeout(Duration::from_secs(30), waiter).await;
    assert_eq!(heard.expect("answered"), again);
}

#[tokio::test]
async fn layout_store_long_poll_answers_at_once_after_a_revision_regression() {
    // A forgotten or evicted document reads as revision 0 while the client still remembers
    // revision 5: the poll must answer instead of parking until the timeout.
    let service = service().session_service;
    let layout = tokio::time::timeout(
        Duration::from_secs(5),
        service.wait_layout("ws", 5, Duration::from_secs(30)),
    )
    .await
    .expect("a regressed revision answers without parking");
    assert_eq!(layout.revision, 0);
}

#[tokio::test]
async fn layout_store_lru_bounds_buckets_and_refreshes_reads_and_writes() {
    let service = service().session_service;
    for index in 0..MAX_LAYOUT_BUCKETS {
        service
            .put_layout(&format!("ws-{index}"), 0, vec![])
            .await
            .unwrap();
    }
    assert_eq!(service.layout("ws-0").revision, 1);
    service.put_layout("ws-1", 1, vec![]).await.unwrap();
    assert!(service.put_layout("ws-2", 0, vec![]).await.is_err());
    // A rejected write to an absent workspace must not allocate or evict a bucket.
    assert!(service.put_layout("missing", 1, vec![]).await.is_err());
    assert_eq!(
        service.pane_continuity.layouts().layouts.len(),
        MAX_LAYOUT_BUCKETS
    );
    for index in MAX_LAYOUT_BUCKETS..MAX_LAYOUT_BUCKETS + 64 {
        service
            .put_layout(&format!("ws-{index}"), 0, vec![])
            .await
            .unwrap();
        assert_eq!(
            service.pane_continuity.layouts().layouts.len(),
            MAX_LAYOUT_BUCKETS
        );
    }
    assert_eq!(service.layout("ws-0").revision, 1);
    assert_eq!(service.layout("ws-1").revision, 2);
    assert_eq!(service.layout("ws-2").revision, 1);
    assert_eq!(service.layout("ws-3").revision, 0);
    assert!(service.put_layout("ws-3", 0, vec![]).await.is_ok());
    assert_eq!(
        service.pane_continuity.layouts().layouts.len(),
        MAX_LAYOUT_BUCKETS
    );
}

#[tokio::test]
async fn layout_store_eviction_wakes_a_parked_poll_without_retaining_a_bucket() {
    use futures_util::FutureExt;
    let service = service().session_service;
    for index in 0..MAX_LAYOUT_BUCKETS {
        service
            .put_layout(&format!("ws-{index}"), 0, vec![])
            .await
            .unwrap();
    }
    let receivers = service.layout_generation.receiver_count();
    let mut waiter = Box::pin(service.wait_layout("ws-0", 1, Duration::from_secs(30)));
    assert!(waiter.as_mut().now_or_never().is_none());
    assert_eq!(service.layout_generation.receiver_count(), receivers + 1);
    // Reading the other buckets makes the parked workspace the LRU bucket.
    for index in 1..MAX_LAYOUT_BUCKETS {
        assert_eq!(service.layout(&format!("ws-{index}")).revision, 1);
    }
    service.put_layout("new", 0, vec![]).await.unwrap();
    let layout = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap();
    assert_eq!(layout.revision, 0);
    assert_eq!(
        service.pane_continuity.layouts().layouts.len(),
        MAX_LAYOUT_BUCKETS
    );
    assert!(!service
        .pane_continuity
        .layouts()
        .layouts
        .iter()
        .any(|layout| layout.workspace_id == "ws-0"));
    assert_eq!(service.layout_generation.receiver_count(), receivers);
}

#[tokio::test]
async fn layout_writes_that_are_refused_fail_or_evict_are_not_announced() {
    let root = tempfile::tempdir().expect("daemon directory");
    PaneContinuityStore::load(root.path())
        .update_layouts(|file| {
            file.layouts = many_layouts(MAX_LAYOUT_BUCKETS);
            Ok::<_, std::convert::Infallible>(())
        })
        .await
        .expect("layouts written")
        .expect("accepted");
    let server = daemon_in(root.path());
    let service = &server.session_service;
    let mut news = LayoutNews::of(service);

    let stale = service.put_layout("ws-9", 0, vec![]).await;
    assert!(matches!(stale, Err(LayoutPutError::Conflict(_))));
    let path = root.path().join(PANE_LAYOUTS_FILE_NAME);
    std::fs::remove_file(&path).expect("remove");
    std::fs::create_dir(&path).expect("block");
    let failed = service.put_layout("ws-9", 1, vec![]).await;
    assert_eq!(failed, Err(LayoutPutError::Unavailable));
    std::fs::remove_dir(&path).expect("unblock");
    service.put_layout("new", 0, vec![]).await.expect("publish");
    assert_eq!(service.layout("ws-0").revision, 0, "evicted");

    assert_eq!(
        news.heard(service).await,
        [LayoutNews::change("new", None, 1)]
    );
}

#[tokio::test]
async fn layout_changes_the_forwarder_missed_are_announced_as_one_read_again() {
    let server = service();
    let service = &server.session_service;
    let mut news = LayoutNews::of(service);
    let mut phone = service.workspace_service.machine_events.subscribe();
    // Written without an await, so the forwarder cannot take any of them before the last one.
    // Each write is small enough to name its documents.
    for count in [32, 64, 96] {
        service
            .pane_continuity
            .update_layouts_blocking(|file| {
                file.layouts = many_layouts(count);
                Ok::<_, std::convert::Infallible>(())
            })
            .expect("layouts written")
            .expect("accepted");
    }

    // The marker of `heard` must come after the "read again", which covers what is still queued.
    let first = tokio::time::timeout(std::time::Duration::from_secs(30), phone.recv()).await;
    assert_eq!(
        first.expect("announced").expect("open")["type"],
        "inventoryInvalidated"
    );
    assert_eq!(news.heard(service).await, [LayoutNews::read_again()]);
    service.put_layout("ws-90", 1, vec![]).await.expect("put");
    assert_eq!(
        news.heard(service).await,
        [LayoutNews::change("ws-90", None, 2)]
    );
}

#[tokio::test]
async fn a_large_layout_write_is_one_read_again_and_pushes_no_other_event_out() {
    let server = service();
    let service = &server.session_service;
    let mut news = LayoutNews::of(service);
    let mut window = service.remote_event_tx.subscribe();
    server
        .remote_state
        .emit_desktop_event("paired-close-refused", serde_json::json!({}));
    let raise = |documents: usize, revision: u64| {
        service
            .pane_continuity
            .update_layouts_blocking(|file| {
                for layout in &mut file.layouts[..documents] {
                    layout.revision = revision;
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .expect("layouts written")
            .expect("accepted");
    };

    service
        .pane_continuity
        .update_layouts_blocking(|file| {
            file.layouts = many_layouts(200);
            Ok::<_, std::convert::Infallible>(())
        })
        .expect("layouts written")
        .expect("accepted");
    assert_eq!(news.heard(service).await, [LayoutNews::read_again()]);
    raise(33, 2);
    assert_eq!(news.heard(service).await, [LayoutNews::read_again()]);
    raise(32, 3);
    let each: Vec<_> = (0..32)
        .map(|index| LayoutNews::change(&format!("ws-{index}"), None, 3))
        .collect();
    assert_eq!(news.heard(service).await, each);

    let first = window.try_recv().expect("the queue never overflowed");
    assert_eq!(first.event, "paired-close-refused");
}

#[tokio::test]
async fn layout_store_unregister_handler_forgets_the_document() {
    let service = service().session_service;
    service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .unwrap();
    service.handle_unregister_workspace("ws").await.unwrap();
    assert_eq!(service.layout("ws"), SharedLayout::empty("ws"));
}

/// The project stays when its removal cannot be saved, so its layout stays with it.
#[tokio::test]
async fn a_removal_the_catalog_refuses_keeps_the_layout() {
    let server = service();
    let service = &server.session_service;
    let repo = tempfile::tempdir().unwrap();
    server
        .handle_register_workspace("ws", repo.path().to_str().unwrap())
        .expect("registered");
    let stored = service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .unwrap();
    // A non-empty directory where the catalog file goes makes its write fail.
    let catalog = &service.workspace_service.catalog_path;
    std::fs::remove_file(catalog).unwrap();
    std::fs::create_dir_all(catalog.join("blocker")).unwrap();

    assert!(service.handle_unregister_workspace("ws").await.is_err());
    assert!(server.workspace_registry.contains("ws"));
    assert_eq!(service.layout("ws"), stored);
    // The removal was recorded before the catalog was touched.
    let layouts = service.pane_continuity.layouts();
    assert!(layouts.removals.contains("ws"));
}

/// A removal that cannot be recorded does not start.
#[tokio::test]
async fn a_removal_that_cannot_be_recorded_keeps_the_project() {
    let server = service();
    let service = &server.session_service;
    let repo = tempfile::tempdir().unwrap();
    server
        .handle_register_workspace("ws", repo.path().to_str().unwrap())
        .expect("registered");
    let stored = service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .unwrap();
    let path = service
        .remote_sessions_path
        .with_file_name(PANE_LAYOUTS_FILE_NAME);
    std::fs::create_dir(path.with_extension(format!("tmp.{}", std::process::id()))).unwrap();

    assert!(service.handle_unregister_workspace("ws").await.is_err());
    assert!(server.workspace_registry.contains("ws"));
    assert_eq!(service.layout("ws"), stored);
}

/// Each point at which a crash can cut a removal off, and what the next start makes of it.
#[tokio::test]
async fn a_start_finishes_only_a_recorded_removal_of_an_absent_project() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Cut {
        BeforeCatalog,
        AfterCatalog,
        AfterCatalogUnreadable,
        Done,
    }
    for cut in [
        Cut::BeforeCatalog,
        Cut::AfterCatalog,
        Cut::AfterCatalogUnreadable,
        Cut::Done,
    ] {
        let root = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let folder = repo.path().to_str().unwrap();
        let catalog = {
            let server = daemon_in(root.path());
            let service = &server.session_service;
            server.handle_register_workspace("ws", folder).unwrap();
            // The catalog does not know "unlisted", and nobody removed it.
            for workspace in ["ws", "unlisted"] {
                service
                    .put_layout(workspace, 0, vec![tab("t1", "s1")])
                    .await
                    .unwrap();
            }
            match cut {
                Cut::Done => service.handle_unregister_workspace("ws").await.unwrap(),
                _ => service.record_removal("ws").await.unwrap(),
            }
            if matches!(cut, Cut::AfterCatalog | Cut::AfterCatalogUnreadable) {
                service.workspace_service.unregister("ws").unwrap();
            }
            service.workspace_service.catalog_path.clone()
        };
        let readable = std::fs::read(&catalog).unwrap();
        if cut == Cut::AfterCatalogUnreadable {
            std::fs::write(&catalog, "damaged").unwrap();
        }

        let restarted = daemon_in(root.path());
        let service = &restarted.session_service;
        service.plan_pane_recovery(false, None).await;
        service.finish_recorded_removals().await;
        let kept = matches!(cut, Cut::BeforeCatalog | Cut::AfterCatalogUnreadable);
        assert_eq!(service.layout("ws").revision > 0, kept, "{cut:?}");
        assert!(service.layout("unlisted").revision > 0, "{cut:?}");
        assert_eq!(
            service.pane_continuity.layouts().removals.is_empty(),
            cut != Cut::AfterCatalogUnreadable,
            "{cut:?}"
        );
        if cut != Cut::AfterCatalogUnreadable {
            // Adding the same folder again brings back only what was never removed.
            restarted.handle_register_workspace("ws", folder).unwrap();
            assert_eq!(service.layout("ws").revision > 0, kept, "{cut:?}");
            continue;
        }
        std::fs::write(&catalog, readable).unwrap();
        let next = daemon_in(root.path());
        next.session_service.plan_pane_recovery(false, None).await;
        next.handle_register_workspace("ws", folder).unwrap();
        assert_eq!(next.session_service.layout("ws").revision, 0);
        assert!(next.session_service.layout("unlisted").revision > 0);
    }
}

#[tokio::test]
async fn layout_store_isolates_worktree_buckets_of_one_workspace() {
    let service = service().session_service;
    // `main` and `wt:feature-a` are separate documents: each starts at revision 0 and their
    // revisions advance independently, so neither publish can overwrite the other.
    assert_eq!(
        service.layout_for("ws", Some("main")),
        SharedLayout::empty_for("ws", Some("main"))
    );
    let main = service
        .put_layout_for("ws", Some("main"), 0, vec![tab("main-1", "s1")])
        .await
        .expect("main publish");
    assert_eq!(
        (main.revision, main.worktree_key.as_deref()),
        (1, Some("main"))
    );
    let feature = service
        .put_layout_for("ws", Some("wt:feature-a"), 0, vec![tab("feature-1", "s2")])
        .await
        .expect("feature publish");
    assert_eq!(
        (feature.revision, feature.worktree_key.as_deref()),
        (1, Some("wt:feature-a"))
    );
    // The second publish of one bucket leaves the other's revision and tabs untouched.
    service
        .put_layout_for("ws", Some("main"), 1, vec![tab("main-2", "s3")])
        .await
        .expect("main republish");
    assert_eq!(
        service.layout_for("ws", Some("main")).tabs,
        vec![tab("main-2", "s3")]
    );
    assert_eq!(service.layout_for("ws", Some("wt:feature-a")).revision, 1);
    assert_eq!(
        service.layout_for("ws", Some("wt:feature-a")).tabs,
        vec![tab("feature-1", "s2")]
    );
    // The legacy workspace-level bucket is a third, independent document.
    assert_eq!(service.layout("ws").revision, 0);
    // A stale base in one bucket conflicts with that bucket, never with a sibling.
    let LayoutPutError::Conflict(conflict) = service
        .put_layout_for("ws", Some("wt:feature-a"), 0, vec![tab("stale", "s4")])
        .await
        .expect_err("base 0 is stale for this bucket")
    else {
        panic!("a stale base is a conflict");
    };
    assert_eq!(conflict.tabs, vec![tab("feature-1", "s2")]);
}

#[tokio::test]
async fn layout_store_forget_clears_every_worktree_bucket() {
    use futures_util::FutureExt;
    let service = service().session_service;
    service
        .put_layout("ws", 0, vec![tab("legacy", "s0")])
        .await
        .unwrap();
    service
        .put_layout_for("ws", Some("main"), 0, vec![tab("m", "s1")])
        .await
        .unwrap();
    service
        .put_layout_for("ws", Some("wt:feature-a"), 0, vec![tab("f", "s2")])
        .await
        .unwrap();
    service
        .put_layout("other", 0, vec![tab("o", "s3")])
        .await
        .unwrap();
    let mut parked =
        Box::pin(service.wait_layout_for("ws", Some("wt:feature-a"), 1, Duration::from_secs(30)));
    assert!(parked.as_mut().now_or_never().is_none());
    service.forget_layout("ws").await.expect("forgotten");
    // The parked poll wakes on the forget and reads the empty document of its own bucket.
    let woken = tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .unwrap();
    assert_eq!(woken, SharedLayout::empty_for("ws", Some("wt:feature-a")));
    for key in [None, Some("main"), Some("wt:feature-a")] {
        assert_eq!(service.layout_for("ws", key).revision, 0, "{key:?}");
    }
    // Another workspace's buckets survive, and a forgotten bucket accepts revision 0 again.
    assert_eq!(service.layout("other").revision, 1);
    assert!(service
        .put_layout_for("ws", Some("main"), 0, vec![])
        .await
        .is_ok());
}

#[tokio::test]
async fn layout_store_worktree_buckets_share_the_lru_bound() {
    let service = service().session_service;
    for index in 0..MAX_LAYOUT_BUCKETS {
        let workspace = format!("ws-{index}");
        service
            .put_layout_for(&workspace, Some("main"), 0, vec![])
            .await
            .unwrap();
    }
    assert_eq!(
        service.pane_continuity.layouts().layouts.len(),
        MAX_LAYOUT_BUCKETS
    );
    // One more bucket evicts the least recently touched one, whichever workspace it belonged to.
    service
        .put_layout_for("fresh", Some("main"), 0, vec![])
        .await
        .unwrap();
    assert_eq!(
        service.pane_continuity.layouts().layouts.len(),
        MAX_LAYOUT_BUCKETS
    );
    assert_eq!(service.layout_for("ws-0", Some("main")).revision, 0);
    assert_eq!(service.layout_for("fresh", Some("main")).revision, 1);
}

#[test]
fn layout_worktree_keys_accept_only_the_three_documented_forms() {
    use crate::remote::machine_protocol::validate_shared_worktree_key;
    for key in [
        "main",
        "wt:feature-a",
        "wt:a",
        "wt:A_1.2-3",
        "ext:0123456789abcdef",
    ] {
        assert!(validate_shared_worktree_key(key), "{key:?}");
    }
    assert!(validate_shared_worktree_key(&format!(
        "wt:{}",
        "a".repeat(128)
    )));
    assert!(validate_shared_worktree_key(&format!(
        "ext:{}",
        "0".repeat(64)
    )));
    for key in [
        "",
        " ",
        "main ",
        " main",
        "MAIN",
        "main:x",
        "main/",
        "/main",
        "C:\\repo",
        "/Users/alice/repo",
        "wt:",
        "wt:a:b",
        "wt:../x",
        "wt:a..b",
        "wt:a/b",
        "wt:a\\b",
        "wt:a b",
        "wt:a\nb",
        "wt:a\0b",
        "ext:",
        "ext:0123456789abcde",
        "ext:0123456789ABCDEF",
        "ext:0123456789abcdefg",
    ] {
        assert!(!validate_shared_worktree_key(key), "{key:?}");
    }
    assert!(!validate_shared_worktree_key(&format!(
        "wt:{}",
        "a".repeat(129)
    )));
    assert!(!validate_shared_worktree_key(&format!(
        "ext:{}",
        "0".repeat(65)
    )));
}

#[test]
fn layout_file_rel_paths_reject_absolute_and_traversal_shapes() {
    use crate::remote::machine_protocol::validate_shared_file_rel_path;
    for path in ["src/main.rs", "README.md", "a/b/c.ts", "a/./b", ".env"] {
        assert!(validate_shared_file_rel_path(path), "{path:?}");
    }
    assert!(validate_shared_file_rel_path(&"a".repeat(512)));
    for path in [
        "",
        "/etc/passwd",
        "../secret",
        "a/../b",
        "a/..",
        "..",
        "C:\\repo\\file.rs",
        "C:/repo/file.rs",
        "a\\b",
        "a\nb",
        "a\0b",
    ] {
        assert!(!validate_shared_file_rel_path(path), "{path:?}");
    }
    assert!(!validate_shared_file_rel_path(&"a".repeat(513)));
}

#[test]
fn layout_leaf_metadata_is_validated_only_when_present() {
    use super::validate_layout_tabs;
    fn leaf_with(kind: Option<&str>, file: Option<&str>) -> SharedTab {
        let mut leaf_tab = tab("t", "s");
        leaf_tab.pane_tree = Some(SharedPane::Leaf {
            leaf_id: "leaf-t".into(),
            backend_session_id: String::new(),
            pane_kind: kind.map(str::to_owned),
            browser_id: None,
            url: None,
            file_rel_path: file.map(str::to_owned),
            dag_run_id: None,
            host_id: None,
            agent_type: None,
            provider_session: None,
        });
        leaf_tab
    }
    // Absent metadata is the legacy shape and stays valid.
    assert!(validate_layout_tabs(&[leaf_with(None, None)]));
    for kind in [
        "terminal",
        "browser",
        "file",
        "changes",
        "dag",
        "remoteDesktop",
    ] {
        assert!(
            validate_layout_tabs(&[leaf_with(Some(kind), None)]),
            "{kind:?}"
        );
    }
    for kind in ["", "Terminal", "editor", "terminal "] {
        assert!(
            !validate_layout_tabs(&[leaf_with(Some(kind), None)]),
            "{kind:?}"
        );
    }
    assert!(validate_layout_tabs(&[leaf_with(
        Some("file"),
        Some("src/main.rs")
    )]));
    for path in ["/etc/passwd", "../secret", "C:\\repo", "a\\b"] {
        assert!(
            !validate_layout_tabs(&[leaf_with(Some("file"), Some(path))]),
            "{path:?}"
        );
    }
}

fn standalone_tab(id: &str, kind: &str, url: Option<&str>, file: Option<&str>) -> SharedTab {
    SharedTab {
        content: Some(SharedTabContent {
            pane_kind: kind.into(),
            url: url.map(str::to_owned),
            file_rel_path: file.map(str::to_owned),
            dag_run_id: None,
            host_id: None,
        }),
        id: id.into(),
        kind: kind.into(),
        label: id.into(),
        pinned: false,
        custom_label: None,
        unpinned: false,
        pane_tree: None,
    }
}

// DaemonServer starts background tasks, so it needs a Tokio runtime.
#[tokio::test]
async fn layout_store_keeps_standalone_tab_content_including_an_unknown_kind() {
    use super::validate_layout_tabs;
    let tabs = vec![
        standalone_tab("file", "file", None, Some("src/main.rs")),
        standalone_tab("web", "browser", Some("https://example.com/docs"), None),
        standalone_tab("board", "whiteboard", None, None),
    ];
    assert!(validate_layout_tabs(&tabs));
    let service = service().session_service;
    service
        .put_layout("ws-standalone", 0, tabs.clone())
        .await
        .expect("publish");

    assert_eq!(service.layout("ws-standalone").tabs, tabs);
    let wire = serde_json::to_value(&tabs[2]).expect("serialize");
    assert_eq!(
        wire["content"],
        serde_json::json!({"paneKind": "whiteboard"})
    );
    assert_eq!(
        serde_json::from_value::<SharedTab>(wire).expect("deserialize"),
        tabs[2]
    );
}

#[test]
fn layout_standalone_tab_content_refuses_absolute_paths_and_file_urls() {
    use super::validate_layout_tabs;
    for path in ["/etc/passwd", "../secret", "C:\\repo"] {
        assert!(
            !validate_layout_tabs(&[standalone_tab("f", "file", None, Some(path))]),
            "{path:?}"
        );
    }
    for url in ["file:///etc/passwd", "data:text/plain,secret"] {
        assert!(
            !validate_layout_tabs(&[standalone_tab("b", "browser", Some(url), None)]),
            "{url:?}"
        );
    }
}

#[test]
fn layout_workspace_ids_are_strict_without_requiring_registration() {
    use super::validate_layout_workspace_id;
    for id in [
        "",
        " ws",
        "ws ",
        "../escape",
        "a..b",
        "a/b",
        "a\\b",
        "a\nb",
        "a\0b",
    ] {
        assert!(!validate_layout_workspace_id(id), "{id:?}");
    }
    assert!(!validate_layout_workspace_id(&"a".repeat(129)));
    assert!(validate_layout_workspace_id(&"a".repeat(128)));
    assert!(validate_layout_workspace_id("ws"));
}

fn pane_tree(depth: usize) -> SharedPane {
    let mut pane = SharedPane::leaf("leaf-0", "s");
    for index in 1..depth {
        pane = SharedPane::Split {
            direction: SharedPaneDirection::Horizontal,
            ratio: 0.5,
            first: Box::new(pane),
            second: Box::new(SharedPane::leaf(format!("leaf-{index}"), "s")),
        };
    }
    pane
}

#[test]
fn layout_tabs_validate_ids_and_exact_size_boundaries() {
    use super::{
        validate_layout_tabs, MAX_SHARED_LAYOUT_TABS, MAX_SHARED_PANE_DEPTH, MAX_SHARED_PANE_LEAVES,
    };
    let mut tabs: Vec<_> = (0..MAX_SHARED_LAYOUT_TABS)
        .map(|index| tab(&format!("t-{index}"), "s"))
        .collect();
    assert!(validate_layout_tabs(&tabs));
    tabs.push(tab("too-many", "s"));
    assert!(!validate_layout_tabs(&tabs));
    assert!(!validate_layout_tabs(&[tab("", "s")]));
    assert!(!validate_layout_tabs(&[tab(" ", "s")]));
    assert!(!validate_layout_tabs(&[tab("t", "s"), tab("t", "s")]));
    let mut nested = tab("t", "s");
    nested.pane_tree = Some(pane_tree(MAX_SHARED_PANE_DEPTH));
    assert!(validate_layout_tabs(&[nested.clone()]));
    nested.pane_tree = Some(pane_tree(MAX_SHARED_PANE_DEPTH + 1));
    assert!(!validate_layout_tabs(&[nested]));
    for leaf_id in ["", " ", "leaf-t-b"] {
        let mut duplicate = split_tab("t");
        if let Some(SharedPane::Split { first, .. }) = &mut duplicate.pane_tree {
            **first = SharedPane::leaf(leaf_id, "s");
        }
        assert!(!validate_layout_tabs(&[duplicate]));
    }
    // A balanced tree reaches the leaf limit without approaching the depth limit.
    let mut panes: Vec<_> = (0..MAX_SHARED_PANE_LEAVES)
        .map(|index| SharedPane::leaf(format!("leaf-{index}"), "s"))
        .collect();
    while panes.len() > 1 {
        let mut next = Vec::new();
        let mut pairs = panes.into_iter();
        while let Some(first) = pairs.next() {
            next.push(SharedPane::Split {
                direction: SharedPaneDirection::Vertical,
                ratio: 0.5,
                first: Box::new(first),
                second: Box::new(pairs.next().unwrap()),
            });
        }
        panes = next;
    }
    let mut balanced = tab("t", "s");
    balanced.pane_tree = panes.pop();
    assert!(validate_layout_tabs(&[balanced.clone()]));
    balanced.pane_tree = Some(SharedPane::Split {
        direction: SharedPaneDirection::Horizontal,
        ratio: 0.5,
        first: Box::new(balanced.pane_tree.take().unwrap()),
        second: Box::new(SharedPane::leaf("extra", "s")),
    });
    assert!(!validate_layout_tabs(&[balanced]));
    // Leaf IDs are scoped per tab, not globally across a layout.
    let first = tab("first", "s");
    let mut second = first.clone();
    second.id = "second".into();
    assert!(validate_layout_tabs(&[first, second]));
}

#[test]
fn layout_store_wire_shape_matches_the_contract() {
    let tabs = vec![SharedTab {
        content: None,
        id: "t1".into(),
        kind: "terminal".into(),
        label: "shell".into(),
        pinned: false,
        custom_label: None,
        unpinned: false,
        pane_tree: Some(SharedPane::Split {
            direction: SharedPaneDirection::Vertical,
            ratio: 0.25,
            first: Box::new(SharedPane::leaf("l1", "s1")),
            second: Box::new(SharedPane::leaf("l2", "s2")),
        }),
    }];
    let document = SharedLayout {
        workspace_id: "ws".into(),
        worktree_key: None,
        revision: 3,
        start_id: None,
        tabs,
    };
    assert_eq!(
        serde_json::to_value(&document).expect("serialize"),
        serde_json::json!({
            "workspaceId": "ws",
            "revision": 3,
            "tabs": [{
                "id": "t1",
                "kind": "terminal",
                "label": "shell",
                "pinned": false,
                "paneTree": {
                    "type": "split",
                    "direction": "vertical",
                    "ratio": 0.25,
                    "first": {"type": "leaf", "leafId": "l1", "backendSessionId": "s1"},
                    "second": {"type": "leaf", "leafId": "l2", "backendSessionId": "s2"},
                },
            }],
        })
    );
    // The worktree bucket rides the same document shape and is omitted when absent.
    let scoped = SharedLayout::empty_for("ws", Some("wt:feature-a"));
    assert_eq!(
        serde_json::to_value(&scoped).expect("serialize"),
        serde_json::json!({"workspaceId": "ws", "worktreeKey": "wt:feature-a", "revision": 0, "tabs": []})
    );
}

#[test]
fn layout_legacy_documents_deserialize_without_worktree_key_or_leaf_metadata() {
    // The exact bytes a `layoutSyncV1` host publishes today: no `worktreeKey`, no leaf metadata
    // and no `backendSessionId` on a non-terminal leaf.
    let legacy = serde_json::json!({
        "workspaceId": "ws",
        "revision": 4,
        "tabs": [
            {
                "id": "t1", "kind": "terminal", "label": "shell", "pinned": false,
                "paneTree": {"type": "leaf", "leafId": "l1", "backendSessionId": "s1"},
            },
            {"id": "t2", "kind": "changes", "label": "changes", "pinned": false, "paneTree": null},
        ],
    });
    let layout: SharedLayout = serde_json::from_value(legacy.clone()).expect("legacy document");
    assert_eq!(layout.worktree_key, None);
    assert_eq!(layout.revision, 4);
    assert_eq!(layout.tabs.len(), 2);
    assert_eq!(
        layout.tabs[0].pane_tree,
        Some(SharedPane::leaf("l1", "s1")),
        "a leaf without metadata reads as a terminal leaf"
    );
    // The absent bucket and metadata stay absent on the way back out.
    assert_eq!(serde_json::to_value(&layout).expect("serialize"), legacy);

    // A leaf that omits `backendSessionId` at all (a non-terminal kind) still decodes.
    let bare: SharedLayout = serde_json::from_value(serde_json::json!({
        "workspaceId": "ws",
        "revision": 1,
        "tabs": [{
            "id": "t", "kind": "browser", "label": "browser", "pinned": false,
            "paneTree": {"type": "leaf", "leafId": "l1", "paneKind": "browser", "url": "https://example.com"},
        }],
    }))
    .expect("a metadata leaf without a backend session");
    match &bare.tabs[0].pane_tree {
        Some(SharedPane::Leaf {
            backend_session_id,
            pane_kind,
            url,
            ..
        }) => {
            assert_eq!(backend_session_id, "");
            assert_eq!(pane_kind.as_deref(), Some("browser"));
            assert_eq!(url.as_deref(), Some("https://example.com"));
        }
        other => panic!("expected a leaf, got {other:?}"),
    }
}

#[test]
fn layout_non_terminal_leaf_metadata_round_trips_losslessly() {
    let leaf = SharedPane::Leaf {
        leaf_id: "leaf-file".into(),
        backend_session_id: String::new(),
        pane_kind: Some("file".into()),
        browser_id: Some("browser-7".into()),
        url: Some("https://example.com/a?b=c".into()),
        file_rel_path: Some("src/main.rs".into()),
        dag_run_id: Some("run-42".into()),
        host_id: Some("host-1".into()),
        agent_type: None,
        provider_session: None,
    };
    let encoded = serde_json::to_value(&leaf).expect("serialize");
    assert_eq!(
        encoded,
        serde_json::json!({
            "type": "leaf",
            "leafId": "leaf-file",
            "backendSessionId": "",
            "paneKind": "file",
            "browserId": "browser-7",
            "url": "https://example.com/a?b=c",
            "fileRelPath": "src/main.rs",
            "dagRunId": "run-42",
            "hostId": "host-1",
        })
    );
    let decoded: SharedPane = serde_json::from_value(encoded).expect("deserialize");
    assert_eq!(decoded, leaf);
}

#[test]
fn layout_terminal_leaf_conversation_identity_round_trips_and_legacy_leaf_decodes() {
    use crate::daemon::protocol::AgentProviderSessionKey;
    use crate::remote::machine_protocol::SharedProviderSession;
    let mut leaf = SharedPane::leaf("leaf-agent", "backend-dead");
    if let SharedPane::Leaf {
        agent_type,
        provider_session,
        ..
    } = &mut leaf
    {
        *agent_type = Some("claude".into());
        *provider_session = Some(SharedProviderSession {
            key: AgentProviderSessionKey::SessionId,
            id: "conv-1".into(),
        });
    }
    let encoded = serde_json::to_value(&leaf).expect("serialize");
    assert_eq!(
        encoded,
        serde_json::json!({
            "type": "leaf",
            "leafId": "leaf-agent",
            "backendSessionId": "backend-dead",
            "agentType": "claude",
            "providerSession": {"key": "session_id", "id": "conv-1"},
        })
    );
    let decoded: SharedPane = serde_json::from_value(encoded).expect("deserialize");
    assert_eq!(decoded, leaf);

    // A legacy leaf carries neither field and decodes to the bare terminal leaf.
    let legacy: SharedPane = serde_json::from_value(serde_json::json!({
        "type": "leaf", "leafId": "leaf-agent", "backendSessionId": "backend-dead",
    }))
    .expect("a legacy leaf");
    assert_eq!(legacy, SharedPane::leaf("leaf-agent", "backend-dead"));
    assert_eq!(
        serde_json::to_value(&legacy).expect("serialize"),
        serde_json::json!({"type": "leaf", "leafId": "leaf-agent", "backendSessionId": "backend-dead"})
    );

    // Only the two provider keys exist on the wire.
    assert!(serde_json::from_value::<SharedPane>(serde_json::json!({
        "type": "leaf", "leafId": "l", "backendSessionId": "b",
        "providerSession": {"key": "transcript", "id": "x"},
    }))
    .is_err());
}

#[test]
fn layout_leaf_conversation_identity_is_validated_only_when_present() {
    use super::validate_layout_tabs;
    use crate::daemon::protocol::AgentProviderSessionKey;
    use crate::remote::machine_protocol::SharedProviderSession;
    fn leaf_with(agent: Option<&str>, id: Option<&str>) -> SharedTab {
        let mut leaf_tab = tab("t", "s");
        if let Some(SharedPane::Leaf {
            agent_type,
            provider_session,
            ..
        }) = &mut leaf_tab.pane_tree
        {
            *agent_type = agent.map(str::to_owned);
            *provider_session = id.map(|id| SharedProviderSession {
                key: AgentProviderSessionKey::ConversationId,
                id: id.to_owned(),
            });
        }
        leaf_tab
    }
    assert!(validate_layout_tabs(&[leaf_with(None, None)]));
    assert!(validate_layout_tabs(&[leaf_with(
        Some("codex"),
        Some("conv-1")
    )]));
    assert!(validate_layout_tabs(&[leaf_with(
        None,
        Some(&"a".repeat(512))
    )]));
    assert!(!validate_layout_tabs(&[leaf_with(Some(""), None)]));
    assert!(!validate_layout_tabs(&[leaf_with(
        Some(&"a".repeat(65)),
        None
    )]));
    assert!(!validate_layout_tabs(&[leaf_with(None, Some(""))]));
    assert!(!validate_layout_tabs(&[leaf_with(
        None,
        Some(&"a".repeat(513))
    )]));
    assert!(!validate_layout_tabs(&[leaf_with(None, Some("a\nb"))]));
}

#[test]
fn layout_documents_keep_leaf_metadata_through_the_store() {
    let leaf = SharedPane::Leaf {
        leaf_id: "leaf-browser".into(),
        backend_session_id: String::new(),
        pane_kind: Some("browser".into()),
        browser_id: Some("b1".into()),
        url: Some("https://example.com".into()),
        file_rel_path: None,
        dag_run_id: None,
        host_id: Some("host-1".into()),
        agent_type: None,
        provider_session: None,
    };
    let mut tab = tab("t1", "s1");
    tab.pane_tree = Some(leaf.clone());
    // The store keeps the document as handed to it: metadata is data, not view state.
    let document = SharedLayout {
        workspace_id: "ws".into(),
        worktree_key: Some("ext:0123456789abcdef".into()),
        revision: 1,
        start_id: None,
        tabs: vec![tab],
    };
    let encoded = serde_json::to_vec(&document).expect("serialize");
    let decoded: SharedLayout = serde_json::from_slice(&encoded).expect("deserialize");
    assert_eq!(decoded, document);
    assert_eq!(decoded.tabs[0].pane_tree.as_ref(), Some(&leaf));
}

/// A daemon whose durable files live in `root`, as a restarted or successor daemon finds them.
fn daemon_in(root: &Path) -> DaemonServer {
    let server = DaemonServer::new_with_paths(Some(root.join("config")), Some(root.join("auth")));
    // The default retirement action exits the test process after a commit.
    server.handover_manager.set_retirement_action(|| {});
    server
}

#[tokio::test]
async fn layout_survives_repeated_daemon_restarts_with_its_tabs_and_revision() {
    let root = tempfile::tempdir().expect("daemon directory");
    {
        let service = daemon_in(root.path()).session_service;
        for revision in 0..3 {
            service
                .put_layout_for("ws", Some("main"), revision, vec![split_tab("t1")])
                .await
                .expect("publish");
        }
    }
    for _ in 0..2 {
        let restarted = daemon_in(root.path());
        let layout = restarted.session_service.layout_for("ws", Some("main"));
        assert_eq!(layout.revision, 3);
        assert_eq!(layout.tabs, vec![split_tab("t1")]);
    }
    let restarted = daemon_in(root.path());
    let next = restarted
        .session_service
        .put_layout_for("ws", Some("main"), 3, vec![tab("t2", "s2")])
        .await
        .expect("the persisted revision is the next base");
    assert_eq!(next.revision, 4);
}

#[tokio::test]
async fn layout_handover_successor_reads_the_tabs_and_revision_of_its_predecessor() {
    let root = tempfile::tempdir().expect("daemon directory");
    let predecessor = daemon_in(root.path());
    // Built before the write, like a candidate that loaded while its predecessor still served.
    let successor = daemon_in(root.path());
    let stored = predecessor
        .session_service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("publish");
    predecessor
        .handover_manager
        .force_prepared_for_test(root.path().join("legacy.sock"));
    predecessor
        .handover_manager
        .commit_handover_v5(&predecessor.terminal_service)
        .expect("commit");
    successor
        .session_service
        .pane_continuity
        .reload()
        .await
        .expect("reload");

    assert_eq!(successor.session_service.layout("ws"), stored);
    // The predecessor gave up its files: it neither writes nor changes what it serves.
    assert_eq!(
        predecessor
            .session_service
            .put_layout("ws", 1, vec![tab("late", "s9")])
            .await,
        Err(LayoutPutError::Unavailable)
    );
    predecessor
        .session_service
        .forget_layout("ws")
        .await
        .expect("nothing to forget after a handover");
    assert_eq!(predecessor.session_service.layout("ws"), stored);
    let next = successor
        .session_service
        .put_layout("ws", 1, vec![tab("t2", "s2")])
        .await
        .expect("the successor writes");
    assert_eq!(next.revision, 2);
}

#[tokio::test]
async fn layout_write_in_progress_at_the_commit_barrier_reaches_the_successor() {
    let root = tempfile::tempdir().expect("daemon directory");
    let predecessor = daemon_in(root.path());
    let successor = daemon_in(root.path());
    let manager = predecessor.handover_manager.clone();
    manager.force_prepared_for_test(root.path().join("legacy.sock"));
    let (committing, commit_started) = std::sync::mpsc::channel();
    manager.notify_when_committing(committing);
    let (entered, write_entered) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let store = predecessor.session_service.pane_continuity.clone();
    let writer = std::thread::spawn(move || {
        store.update_layouts_blocking(|file| {
            entered.send(()).expect("test is waiting");
            released
                .recv_timeout(Duration::from_secs(10))
                .expect("released");
            file.layouts.push(SharedLayout {
                workspace_id: "ws".into(),
                worktree_key: None,
                revision: 1,
                start_id: None,
                tabs: vec![tab("t1", "s1")],
            });
            Ok::<_, std::convert::Infallible>(())
        })
    });
    write_entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the write is in progress");
    let terminals = predecessor.terminal_service.clone();
    let commit = std::thread::spawn(move || manager.commit_handover_v5(&terminals));
    commit_started
        .recv_timeout(Duration::from_secs(10))
        .expect("the commit gate closed");
    release.send(()).expect("writer is waiting");
    writer
        .join()
        .expect("writer thread")
        .expect("written")
        .expect("accepted");
    commit.join().expect("commit thread").expect("commit");
    successor
        .session_service
        .pane_continuity
        .reload()
        .await
        .expect("reload");

    assert_eq!(successor.session_service.layout("ws").revision, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layout_put_racing_the_commit_barrier_is_in_the_successor_or_refused() {
    let root = tempfile::tempdir().expect("daemon directory");
    let predecessor = daemon_in(root.path());
    let successor = daemon_in(root.path());
    let manager = predecessor.handover_manager.clone();
    manager.force_prepared_for_test(root.path().join("legacy.sock"));
    let terminals = predecessor.terminal_service.clone();
    let commit = tokio::task::spawn_blocking(move || manager.commit_handover_v5(&terminals));
    let put = predecessor
        .session_service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await;
    commit.await.expect("commit task").expect("commit");
    successor
        .session_service
        .pane_continuity
        .reload()
        .await
        .expect("reload");

    let read = successor.session_service.layout("ws");
    match put {
        Ok(stored) => assert_eq!(read, stored),
        Err(error) => {
            assert_eq!(error, LayoutPutError::Unavailable);
            assert_eq!(read, SharedLayout::empty("ws"));
        }
    }
}

#[tokio::test]
async fn layout_writes_resume_after_each_failed_commit() {
    let root = tempfile::tempdir().expect("daemon directory");
    let server = daemon_in(root.path());
    let manager = &server.handover_manager;
    manager.force_prepared_for_test(root.path().join("legacy.sock"));
    manager.inject_commit_fault(Some(CommitFault::DecisionWrite));
    for revision in 0..2 {
        manager
            .commit_handover_v5(&server.terminal_service)
            .expect_err("the decision write fails");
        server
            .session_service
            .put_layout("ws", revision, vec![tab("t1", "s1")])
            .await
            .expect("the predecessor is still the owner");
    }
}

#[tokio::test]
async fn layout_failed_write_is_typed_and_leaves_the_served_document_unchanged() {
    use futures_util::FutureExt;
    let server = service();
    let service = &server.session_service;
    let stored = service
        .put_layout("ws", 0, vec![tab("t1", "s1")])
        .await
        .expect("publish");
    let path = service
        .remote_sessions_path
        .with_file_name(PANE_LAYOUTS_FILE_NAME);
    // A directory where the temporary file goes makes the write fail.
    let blocker = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::create_dir(&blocker).expect("block the temporary file");
    let mut parked = Box::pin(service.wait_layout("ws", 1, Duration::from_secs(30)));
    assert!(parked.as_mut().now_or_never().is_none());
    let generation = service.layout_generation.subscribe();

    assert_eq!(
        service.put_layout("ws", 1, vec![tab("t2", "s2")]).await,
        Err(LayoutPutError::Unavailable)
    );
    assert!(service.forget_layout("ws").await.is_err());
    assert_eq!(service.layout("ws"), stored);
    assert!(!generation.has_changed().expect("sender alive"));

    std::fs::remove_dir(&blocker).expect("unblock the temporary file");
    let next = service
        .put_layout("ws", 1, vec![tab("t2", "s2")])
        .await
        .expect("the retry is accepted");
    let woken = tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("a saved write wakes the poll");
    assert_eq!(woken, next);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layout_concurrent_puts_at_one_revision_give_one_success_and_one_conflict() {
    let server = service();
    let service = &server.session_service;
    let (first, second) = tokio::join!(
        service.put_layout("ws", 0, vec![tab("a", "s1")]),
        service.put_layout("ws", 0, vec![tab("b", "s2")]),
    );
    let (winner, loser) = match (first, second) {
        (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => (winner, loser),
        outcome => panic!("expected one success and one conflict: {outcome:?}"),
    };
    assert_eq!(winner.revision, 1);
    assert_eq!(loser, LayoutPutError::Conflict(winner.clone()));
    assert_eq!(service.layout("ws"), winner);
}

/// Registers `live` as a session this daemon owns.
fn insert_live_pane(service: &crate::daemon::session_service::DaemonSessionService) {
    service.session_metadata.write().insert(
        "live".into(),
        StoredSessionMeta {
            lineage: None,
            spawned_agent: None,
            continuity_not_saved: false,
            client_request_id: "live-request".into(),
            machine_session: None,
            workspace_id: "ws-0".into(),
            worktree: None,
            cwd: "/work".into(),
            provider_claim: None,
            spawn_fingerprint: SpawnRequestFingerprint {
                workspace_id: "ws-0".into(),
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
                requested_session_id: None,
            },
            launch_profile: None,
            pane_name: None,
            created_at_unix_ms: None,
        },
    );
}

#[tokio::test]
async fn layout_eviction_spares_documents_with_a_live_or_restorable_pane() {
    let server = service();
    let service = &server.session_service;
    insert_live_pane(service);
    service
        .pane_continuity
        .update_records(|file| {
            file.records.insert(
                "lost".into(),
                PaneRecord {
                    session_id: "lost".into(),
                    workspace_id: "ws-1".into(),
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
                    shell: None,
                    client_request_id: "lost-request".into(),
                    processes: Vec::new(),
                    state: PaneState::NotRunning,
                    continuity: PaneContinuity::default(),
                    attempts: 0,
                    last_attempt_at_ms: None,
                    replacement_id: None,
                    recovered_from: None,
                    exit_code: None,
                    reason: None,
                    updated_at_ms: 1,
                },
            );
            Ok::<_, std::convert::Infallible>(())
        })
        .await
        .expect("records written")
        .expect("accepted");
    for index in 0..MAX_LAYOUT_BUCKETS {
        let session = match index {
            0 => "live",
            1 => "lost",
            _ => "gone",
        };
        service
            .put_layout(&format!("ws-{index}"), 0, vec![tab("t", session)])
            .await
            .expect("fill");
    }

    service.put_layout("new", 0, vec![]).await.expect("publish");

    assert_eq!(service.layout("ws-0").revision, 1);
    assert_eq!(service.layout("ws-1").revision, 1);
    assert_eq!(service.layout("ws-2").revision, 0);
}

#[tokio::test]
async fn layout_eviction_takes_the_oldest_when_every_document_has_a_live_pane() {
    let server = service();
    let service = &server.session_service;
    service
        .pane_continuity
        .update_layouts(|file| {
            file.layouts = (0..MAX_LAYOUT_BUCKETS)
                .map(|index| SharedLayout {
                    workspace_id: format!("ws-{index}"),
                    worktree_key: None,
                    revision: 1,
                    start_id: None,
                    tabs: vec![tab("t", "live")],
                })
                .collect();
            Ok::<_, std::convert::Infallible>(())
        })
        .await
        .expect("layouts written")
        .expect("accepted");
    insert_live_pane(service);

    service.put_layout("new", 0, vec![]).await.expect("publish");

    assert_eq!(
        service.pane_continuity.layouts().layouts.len(),
        MAX_LAYOUT_BUCKETS
    );
    assert_eq!(service.layout("ws-0").revision, 0);
    assert_eq!(service.layout("ws-1").revision, 1);
}
