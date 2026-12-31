//! Which running panes without a tab get one, and when. The clock is paused: it moves only once every
//! task is idle, so what is due by then has happened when a wait returns.
use ferryx_daemon::daemon::pane_continuity::records::{SpawnedPane, TAB_GRACE_MS};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneRecord, PaneState, PaneTab, PANE_LAYOUTS_FILE_NAME,
};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::{
    DaemonSessionService, LayoutPutError, MAX_LAYOUT_BUCKETS, MAX_SHARED_LAYOUT_TABS,
};
use ferryx_daemon::remote::machine_protocol::{
    validate_shared_worktree_key, SharedLayout, SharedPane, SharedTab,
};
use ferryx_worktree::WorktreeIdentity;
use std::path::{Path, PathBuf};
use std::{convert::Infallible, process::Command, sync::Arc, time::Duration};

const GRACE: Duration = Duration::from_millis(TAB_GRACE_MS);
const MAIN: Option<&str> = Some("main");

/// A leaf of a document, as (worktree, tab, session).
type Leaf = (String, String, String);
const NONE: [Leaf; 0] = [];

/// One state directory and repository that successive daemons start from.
struct Host {
    root: tempfile::TempDir,
    repo: tempfile::TempDir,
}

struct Daemon {
    service: Arc<DaemonSessionService>,
    _server: DaemonServer,
}

fn git(repo: &Path, args: &[&str]) {
    let done = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
}

impl Host {
    fn new() -> Self {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init"]);
        Self {
            root: tempfile::tempdir().unwrap(),
            repo,
        }
    }

    fn start(&self) -> Daemon {
        let server = DaemonServer::new_with_paths(
            Some(self.root.path().join("config")),
            Some(self.root.path().join("auth")),
        );
        server
            .handle_register_workspace("ws", self.repo.path().to_str().unwrap())
            .unwrap();
        Daemon {
            service: server.session_service.clone(),
            _server: server,
        }
    }

    /// A pane as a daemon records it that took it over: nothing is known of its tab.
    fn pane(&self, session_id: &str) -> PaneRecord {
        SpawnedPane {
            session_id,
            workspace_id: "ws",
            worktree: None,
            cwd: self.repo.path().to_string_lossy().into_owned(),
            size: (80, 24),
            client_request_id: session_id,
            account_id: None,
            shell: None,
            startup: None,
            pid: None,
            restore: None,
        }
        .into_record()
    }
}

fn tab(id: &str, session_id: &str) -> SharedTab {
    SharedTab {
        content: None,
        id: id.into(),
        kind: "terminal".into(),
        label: id.into(),
        pinned: false,
        pane_tree: Some(SharedPane::leaf(id, session_id)),
    }
}

impl Daemon {
    async fn put(&self, key: Option<&str>, tabs: Vec<SharedTab>) {
        let base = self.service.layout_for("ws", key).revision;
        self.service
            .put_layout_for("ws", key, base, tabs)
            .await
            .unwrap();
    }

    /// Every leaf of every document.
    fn leaves(&self) -> Vec<Leaf> {
        let mut leaves = Vec::new();
        for layout in &self.service.pane_continuity.layouts().layouts {
            for tab in &layout.tabs {
                let Some(SharedPane::Leaf {
                    backend_session_id, ..
                }) = &tab.pane_tree
                else {
                    panic!("only tabs of one pane are used here");
                };
                leaves.push((
                    layout.worktree_key.clone().unwrap_or_default(),
                    tab.id.clone(),
                    backend_session_id.clone(),
                ));
            }
        }
        leaves
    }

    /// Replaces every document at once: `shown` in the first, and nothing in the others.
    fn write_documents(&self, count: usize, revision: u64, shown: &[&str]) {
        let Ok(()) = self
            .service
            .pane_continuity
            .update_layouts_blocking(|file| {
                file.layouts = (0..count)
                    .map(|index| SharedLayout {
                        workspace_id: "ws".into(),
                        worktree_key: Some(format!("wt:{index}")),
                        revision,
                        tabs: match index {
                            0 => shown.iter().map(|id| tab(id, id)).collect(),
                            _ => vec![],
                        },
                    })
                    .collect();
                Ok::<_, Infallible>(())
            })
            .unwrap();
    }

    fn tab_of(&self, session_id: &str) -> Option<PaneTab> {
        self.service.pane_records.get(session_id).unwrap().tab
    }
}

/// The one leaf the daemon gives `session_id` in `worktree`.
fn placed(worktree: &str, session_id: &str) -> Leaf {
    leaf(worktree, &format!("tab:owner-{session_id}"), session_id)
}

fn leaf(worktree: &str, tab: &str, session_id: &str) -> Leaf {
    (worktree.into(), tab.into(), session_id.into())
}

async fn pass(time: Duration) {
    tokio::time::sleep(time).await;
}

#[tokio::test(start_paused = true)]
async fn an_adopted_pane_without_a_tab_gets_one_and_a_second_start_adds_none() {
    let host = Host::new();
    let first = host.start();
    first.service.pane_records.adopt(vec![host.pane("p")]).await;
    first.service.settle_pending_restores().await;
    assert_eq!(first.tab_of("p"), Some(PaneTab::Awaited));
    assert_eq!(first.leaves(), NONE, "a desktop may still place it");
    pass(GRACE * 2).await;
    assert_eq!(first.leaves(), [placed("main", "p")]);
    assert_eq!(first.tab_of("p"), None);
    let layout = first.service.layout_for("ws", MAIN);
    drop(first);

    let second = host.start();
    second
        .service
        .pane_records
        .adopt(vec![host.pane("p")])
        .await;
    second.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    assert_eq!(second.service.layout_for("ws", MAIN), layout);
}

#[tokio::test(start_paused = true)]
async fn a_leaf_a_plain_put_dropped_is_back_once_after_the_grace_period() {
    let host = Host::new();
    let daemon = host.start();
    daemon
        .service
        .pane_records
        .adopt(vec![host.pane("p")])
        .await;
    daemon.put(MAIN, vec![tab("desk", "p")]).await;
    daemon.put(MAIN, vec![]).await;

    pass(GRACE - Duration::from_secs(1)).await;
    assert_eq!(daemon.leaves(), NONE);
    assert_eq!(daemon.tab_of("p"), None);
    pass(Duration::from_secs(2)).await;
    assert_eq!(daemon.leaves(), [placed("main", "p")]);
    pass(GRACE * 6).await;
    assert_eq!(daemon.service.layout_for("ws", MAIN).revision, 3);

    // A window that drops it again starts the time again.
    daemon.put(MAIN, vec![]).await;
    pass(GRACE / 2).await;
    daemon.put(MAIN, vec![tab("desk", "p")]).await;
    daemon.put(MAIN, vec![]).await;
    pass(GRACE - Duration::from_secs(1)).await;
    assert_eq!(daemon.leaves(), NONE);
    pass(Duration::from_secs(2)).await;
    assert_eq!(daemon.leaves(), [placed("main", "p")]);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_pane_is_back_in_the_document_that_showed_it() {
    let host = Host::new();
    let daemon = host.start();
    let mut left = host.pane("left");
    left.cwd = host.root.path().to_string_lossy().into_owned();
    let side = Some("wt:side");
    daemon
        .service
        .pane_records
        .adopt(vec![left, host.pane("side")])
        .await;
    daemon.put(MAIN, vec![tab("desk", "left")]).await;
    daemon.put(side, vec![tab("desk", "side")]).await;
    daemon.put(MAIN, vec![]).await;
    daemon.put(side, vec![]).await;
    pass(GRACE * 2).await;
    assert_eq!(
        daemon.leaves(),
        [placed("main", "left"), placed("wt:side", "side")]
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_whose_shell_left_the_project_gets_a_tab_in_its_main_checkout() {
    let host = Host::new();
    let daemon = host.start();
    let mut left = host.pane("left");
    left.cwd = host.root.path().to_string_lossy().into_owned();
    daemon
        .service
        .pane_records
        .adopt(vec![left, host.pane("stayed")])
        .await;
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    assert_eq!(
        daemon.leaves(),
        [placed("main", "left"), placed("main", "stayed")]
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_dropped_from_a_split_tab_is_back_beside_it() {
    let host = Host::new();
    let daemon = host.start();
    let panes = ["a", "b"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    // The tab the daemon once made for `b` was split, and keeps its id without `b`.
    let mut split = tab("tab:owner-b", "a");
    split.pane_tree = Some(
        serde_json::from_value(serde_json::json!({
            "type": "split", "direction": "horizontal", "ratio": 0.5,
            "first": SharedPane::leaf("l1", "a"), "second": SharedPane::leaf("l2", "b"),
        }))
        .unwrap(),
    );
    daemon.put(MAIN, vec![split]).await;
    daemon.put(MAIN, vec![tab("tab:owner-b", "a")]).await;
    pass(GRACE * 2).await;
    assert_eq!(
        daemon.leaves(),
        [
            leaf("main", "tab:owner-b", "a"),
            leaf("main", "tab:owner-b-2", "b")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn many_panes_without_a_tab_get_theirs_at_once_up_to_the_limit_of_a_document() {
    const REST: usize = 12;
    const ENDED: usize = 20;
    let host = Host::new();
    let daemon = host.start();
    let recorder = &daemon.service.pane_records;
    let ids: Vec<_> = (0..MAX_SHARED_LAYOUT_TABS + REST)
        .map(|index| format!("p{index:03}"))
        .collect();
    recorder
        .adopt(ids.iter().map(|id| host.pane(id)).collect())
        .await;
    let mut changes = daemon.service.pane_continuity.subscribe_layout_changes();
    daemon.service.settle_pending_restores().await;
    pass(GRACE + Duration::from_secs(1)).await;
    let (shown, rest) = ids.split_at(MAX_SHARED_LAYOUT_TABS);
    let expected: Vec<_> = shown.iter().map(|id| placed("main", id)).collect();
    assert_eq!(daemon.leaves(), expected);
    let layout = daemon.service.layout_for("ws", MAIN);
    // Desktops take a document with one revision for each of its tabs for the owner's alone.
    assert_eq!(layout.revision, MAX_SHARED_LAYOUT_TABS as u64);
    assert_eq!(changes.try_recv().unwrap().revision, layout.revision);
    assert!(changes.try_recv().is_err(), "all in one write");
    for id in rest {
        assert_eq!(daemon.tab_of(id), Some(PaneTab::Awaited), "{id}");
    }

    // The others get theirs once tabs are closed.
    for id in &shown[..ENDED] {
        let mut ended = recorder.get(id).unwrap();
        ended.state = PaneState::Closed;
        recorder.stage(ended);
    }
    recorder.flush_blocking().unwrap();
    daemon.put(MAIN, layout.tabs[ENDED..].to_vec()).await;
    pass(Duration::from_secs(6 * 60)).await;
    let expected: Vec<_> = ids[ENDED..].iter().map(|id| placed("main", id)).collect();
    assert_eq!(daemon.leaves(), expected);
}

/// Another writer is ahead of the daemon, which has already found that the pane needs a tab.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pane_named_or_closed_just_before_the_daemon_writes_gets_no_leaf() {
    for named in [true, false] {
        let host = Host::new();
        let daemon = host.start();
        let service = &daemon.service;
        let recorder = &service.pane_records;
        recorder.stage_spawned(host.pane("p"), None);
        recorder.flush_blocking().unwrap();

        let store = Arc::clone(&service.pane_continuity);
        let (holds, held) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let writer = tokio::task::spawn_blocking(move || {
            store.update_layouts_blocking(|file| {
                holds.send(()).unwrap();
                released.recv().unwrap();
                if named {
                    file.layouts.push(SharedLayout {
                        workspace_id: "ws".into(),
                        worktree_key: Some("wt:side".into()),
                        revision: 1,
                        tabs: vec![tab("desk", "p")],
                    });
                }
                Ok::<_, Infallible>(())
            })
        });
        held.await.unwrap();
        let users = Arc::strong_count(&service.pane_continuity);
        let placing = tokio::spawn({
            let service = Arc::clone(service);
            async move { service.place_awaited_pane("p").await }
        });
        // Its write has a handle of the store.
        let queued = async {
            while Arc::strong_count(&service.pane_continuity) <= users {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), queued)
            .await
            .expect("the daemon writes a leaf");
        if !named {
            let mut closed = recorder.get("p").unwrap();
            closed.state = PaneState::Closed;
            recorder.stage(closed);
            recorder.flush_blocking().unwrap();
        }
        release.send(()).unwrap();
        writer.await.unwrap().unwrap().unwrap();
        assert!(placing.await.unwrap(), "nothing is left to place");
        let expected: &[Leaf] = &[leaf("wt:side", "desk", "p")];
        assert_eq!(daemon.leaves(), if named { expected } else { &[] });
    }
}

#[tokio::test(start_paused = true)]
async fn a_leaf_dropped_by_a_large_write_or_missed_by_a_full_channel_is_back() {
    let host = Host::new();
    let daemon = host.start();
    let panes = ["large", "forgotten"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    // One announcement stands for more documents than a window can be told of one by one.
    daemon.write_documents(40, 1, &["large"]);
    daemon.write_documents(40, 2, &[]);
    pass(GRACE * 2).await;
    assert_eq!(daemon.leaves(), [placed("wt:0", "large")]);
    daemon.write_documents(40, 3, &["large", "forgotten"]);
    daemon.service.forget_layout("ws").await.unwrap();
    pass(GRACE * 2).await;
    assert_eq!(daemon.leaves(), NONE, "nobody took them out of a document");

    daemon.write_documents(1, 4, &["large", "forgotten"]);
    pass(Duration::from_secs(1)).await;
    // No task runs in between, so the first change is lost.
    for revision in 5..80 {
        daemon.write_documents(1, revision, &["forgotten"]);
    }
    pass(GRACE - Duration::from_secs(1)).await;
    assert_eq!(daemon.leaves(), [leaf("wt:0", "forgotten", "forgotten")]);
    pass(Duration::from_secs(2)).await;
    assert_eq!(
        daemon.leaves(),
        [
            leaf("wt:0", "forgotten", "forgotten"),
            placed("main", "large")
        ]
    );
}

/// Desktops still fill the document without a worktree, but no window or phone shows its tabs.
#[tokio::test(start_paused = true)]
async fn a_dropped_pane_is_back_although_the_workspace_level_document_names_it() {
    let host = Host::new();
    let daemon = host.start();
    let panes = ["main", "level"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    daemon
        .put(None, vec![tab("main", "main"), tab("level", "level")])
        .await;
    daemon.put(MAIN, vec![tab("desk", "main")]).await;
    daemon.put(MAIN, vec![]).await;
    daemon.put(None, vec![tab("main", "main")]).await;
    pass(GRACE * 2).await;
    let mut leaves = daemon.leaves();
    leaves.sort();
    assert_eq!(
        leaves,
        [
            leaf("", "main", "main"),
            placed("main", "level"),
            placed("main", "main")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_pane_only_the_workspace_level_document_names_gets_a_tab() {
    let host = Host::new();
    let daemon = host.start();
    let recorder = &daemon.service.pane_records;
    recorder.adopt(vec![host.pane("adopted")]).await;
    recorder.stage_spawned(host.pane("new"), None);
    recorder.flush_blocking().unwrap();
    let tabs = ["adopted", "new"].map(|id| tab(id, id));
    daemon.put(None, tabs.into()).await;
    assert_eq!(daemon.tab_of("new"), Some(PaneTab::Awaited));
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    let mut leaves = daemon.leaves();
    leaves.sort();
    assert_eq!(
        leaves,
        [
            leaf("", "adopted", "adopted"),
            leaf("", "new", "new"),
            placed("main", "adopted"),
            placed("main", "new")
        ]
    );
    assert_eq!(daemon.tab_of("new"), None);
}

#[tokio::test(start_paused = true)]
async fn a_pane_dropped_just_before_its_project_is_forgotten_gets_no_tab() {
    let host = Host::new();
    let daemon = host.start();
    daemon
        .service
        .pane_records
        .adopt(vec![host.pane("p")])
        .await;
    for forgotten in ["ws", "other"] {
        daemon
            .service
            .put_layout_for("other", MAIN, 0, vec![])
            .await
            .unwrap();
        daemon.put(MAIN, vec![tab("desk", "p")]).await;
        daemon.put(MAIN, vec![]).await;
        daemon.service.forget_layout(forgotten).await.unwrap();
        pass(GRACE * 2).await;
        let expected = [placed("main", "p")];
        let shown: &[Leaf] = if forgotten == "ws" { &[] } else { &expected };
        assert_eq!(daemon.leaves(), shown, "forgot {forgotten}");
        daemon.service.forget_layout("other").await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_pane_closed_while_it_waits_leaves_nothing_behind() {
    let host = Host::new();
    let daemon = host.start();
    let recorder = &daemon.service.pane_records;
    recorder.adopt(vec![host.pane("p")]).await;
    daemon.put(MAIN, vec![tab("desk", "p")]).await;
    daemon.put(MAIN, vec![]).await;
    // A file cannot be renamed over a directory.
    let file = host.root.path().join(PANE_LAYOUTS_FILE_NAME);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    pass(GRACE + Duration::from_secs(1)).await;
    assert_eq!(daemon.tab_of("p"), Some(PaneTab::Awaited));
    assert_eq!(recorder.last_shown_count(), 1);
    recorder.close_absent("p").await.unwrap();
    pass(Duration::from_secs(1)).await;
    assert_eq!(recorder.last_shown_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_tab_moved_between_two_documents_is_not_placed_again() {
    let host = Host::new();
    let daemon = host.start();
    daemon
        .service
        .pane_records
        .adopt(vec![host.pane("p")])
        .await;
    let side = Some("wt:side");
    daemon.put(MAIN, vec![tab("desk", "p")]).await;
    // Out of the old document first, and then into the new one first.
    daemon.put(MAIN, vec![]).await;
    pass(GRACE / 2).await;
    daemon.put(side, vec![tab("desk", "p")]).await;
    pass(GRACE * 2).await;
    assert_eq!(daemon.leaves(), [leaf("wt:side", "desk", "p")]);
    daemon.put(MAIN, vec![tab("desk", "p")]).await;
    daemon.put(side, vec![]).await;
    pass(GRACE * 2).await;
    assert_eq!(daemon.leaves(), [leaf("main", "desk", "p")]);
}

#[tokio::test(start_paused = true)]
async fn a_desktop_that_places_a_pane_during_the_grace_period_leaves_one_leaf() {
    let host = Host::new();
    let daemon = host.start();
    let panes = ["adopted", "dropped"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    daemon.put(MAIN, vec![tab("old", "dropped")]).await;
    daemon.service.settle_pending_restores().await;
    daemon.put(MAIN, vec![]).await;
    pass(GRACE / 2).await;
    // One in the document the daemon would write, one elsewhere.
    daemon.put(MAIN, vec![tab("desk", "dropped")]).await;
    daemon
        .put(Some("wt:side"), vec![tab("side", "adopted")])
        .await;
    pass(GRACE * 6).await;
    assert_eq!(
        daemon.leaves(),
        [
            leaf("main", "desk", "dropped"),
            leaf("wt:side", "side", "adopted")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_saved_tab_takes_the_place_of_the_one_the_daemon_gave_its_pane_in_another_worktree() {
    let host = Host::new();
    let daemon = host.start();
    let side = Some("wt:side");
    let panes = ["p", "other"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    let mut leaves = daemon.leaves();
    leaves.sort();
    assert_eq!(leaves, [placed("main", "other"), placed("main", "p")]);
    let given = daemon.service.layout_for("ws", MAIN);

    // The document for a whole project is on nobody's screen.
    daemon.put(None, vec![tab("desk", "p")]).await;
    assert_eq!(daemon.service.layout_for("ws", MAIN), given);
    daemon.put(None, vec![]).await;

    // Two desktops publish the same saved tab: the second meets the document of the first.
    let mut changes = daemon.service.pane_continuity.subscribe_layout_changes();
    daemon.put(side, vec![tab("desk", "p")]).await;
    let refused = daemon
        .service
        .put_layout_for("ws", side, 0, vec![tab("desk", "p")])
        .await;
    assert!(matches!(refused, Err(LayoutPutError::Conflict(_))));
    let mut leaves = daemon.leaves();
    leaves.sort();
    let one_each = [placed("main", "other"), leaf("wt:side", "desk", "p")];
    assert_eq!(leaves, one_each);
    let left = daemon.service.layout_for("ws", MAIN);
    assert_eq!(left.revision, given.revision + 1);
    let mut announced: Vec<_> = std::iter::from_fn(|| changes.try_recv().ok())
        .map(|change| (change.worktree_key, change.revision, change.dropped))
        .collect();
    announced.sort_by_key(|(key, ..)| key.clone());
    assert_eq!(
        announced,
        [
            (Some("main".into()), left.revision, vec![]),
            (Some("wt:side".into()), 1, vec![])
        ]
    );

    // A window that saved the daemon's tab too does not bring it back.
    daemon.put(MAIN, given.tabs).await;
    pass(GRACE * 6).await;
    let mut leaves = daemon.leaves();
    leaves.sort();
    assert_eq!(leaves, one_each);
    let record = daemon.service.pane_records.get("p").unwrap();
    assert_eq!((record.state, record.tab), (PaneState::Running, None));
}

#[tokio::test(start_paused = true)]
async fn only_the_pane_the_daemon_placed_leaves_a_tab_that_was_split_since() {
    let host = Host::new();
    let daemon = host.start();
    let side = Some("wt:side");
    let panes = ["p", "beside"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    let mut split = tab("tab:owner-p", "p");
    split.pane_tree = Some(
        serde_json::from_value(serde_json::json!({
            "type": "split", "direction": "horizontal", "ratio": 0.5,
            "first": SharedPane::leaf("pane:owner-p", "p"), "second": SharedPane::leaf("l2", "beside"),
        }))
        .unwrap(),
    );
    daemon.put(MAIN, vec![split]).await;
    daemon.put(side, vec![tab("desk", "p")]).await;
    let mut leaves = daemon.leaves();
    leaves.sort();
    assert_eq!(
        leaves,
        [
            leaf("main", "tab:owner-p", "beside"),
            leaf("wt:side", "desk", "p")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_tab_of_the_daemon_that_is_moved_to_another_worktree_is_only_there() {
    let host = Host::new();
    let daemon = host.start();
    let side = Some("wt:side");
    daemon
        .service
        .pane_records
        .adopt(vec![host.pane("p")])
        .await;
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    let given = daemon.service.layout_for("ws", MAIN);
    daemon.put(side, given.tabs.clone()).await;
    assert_eq!(daemon.leaves(), [placed("wt:side", "p")]);
    // The desktop that moved it writes the document it took the tab from as well.
    let late = daemon
        .service
        .put_layout_for("ws", MAIN, given.revision, vec![])
        .await;
    assert!(matches!(late, Err(LayoutPutError::Conflict(_))));
    pass(GRACE * 6).await;
    assert_eq!(daemon.leaves(), [placed("wt:side", "p")]);
}

#[tokio::test(start_paused = true)]
async fn an_evicted_document_places_nothing_and_a_full_store_evicts_none_for_a_tab() {
    let host = Host::new();
    let daemon = host.start();
    let panes = ["evicted", "shown"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_layouts(|file| {
            file.layouts = (0..MAX_LAYOUT_BUCKETS)
                .map(|index| SharedLayout {
                    workspace_id: "ws".into(),
                    worktree_key: Some(format!("wt:{index}")),
                    revision: 1,
                    tabs: vec![tab("t", if index == 0 { "evicted" } else { "shown" })],
                })
                .collect();
            Ok::<_, Infallible>(())
        })
        .await
        .unwrap();
    daemon.put(Some("wt:new"), vec![tab("t", "shown")]).await;
    assert_eq!(daemon.service.layout_for("ws", Some("wt:0")).revision, 0);
    let full = daemon.service.pane_continuity.layouts();
    pass(GRACE * 3).await;
    assert_eq!(daemon.tab_of("evicted"), None);
    assert_eq!(daemon.service.pane_continuity.layouts(), full);

    // The next start does not know why it has no tab.
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 3).await;
    assert_eq!(daemon.service.pane_continuity.layouts(), full);
}

#[tokio::test(start_paused = true)]
async fn a_forgotten_document_and_a_removed_project_place_nothing() {
    let host = Host::new();
    let daemon = host.start();
    let mut gone = host.pane("gone");
    gone.workspace_id = "gone".into();
    let panes = vec![host.pane("forgotten"), gone];
    daemon.service.pane_records.adopt(panes).await;
    daemon.put(MAIN, vec![tab("t", "forgotten")]).await;
    daemon.service.forget_layout("ws").await.unwrap();
    for (base, tabs) in [vec![tab("t", "gone")], vec![]].into_iter().enumerate() {
        daemon
            .service
            .put_layout_for("gone", MAIN, base as u64, tabs)
            .await
            .unwrap();
    }
    pass(GRACE * 3).await;
    assert_eq!(daemon.leaves(), NONE);
    assert_eq!(daemon.tab_of("forgotten"), None);

    let mut gone = daemon.service.pane_records.get("forgotten").unwrap();
    gone.state = PaneState::Closed;
    daemon.service.pane_records.stage(gone);
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 3).await;
    assert_eq!(daemon.leaves(), NONE);
    assert_eq!(daemon.tab_of("gone"), None);
}

#[tokio::test(start_paused = true)]
async fn a_removed_a_hub_and_a_background_pane_get_no_tab() {
    let host = Host::new();
    let daemon = host.start();
    let recorder = &daemon.service.pane_records;
    let mut removed = host.pane("removed");
    removed.remove_panes = true;
    let mut hub = host.pane("hub");
    hub.client_request_id = "hub-1-worker".into();
    let mut background = host.pane("background");
    background.tab = Some(PaneTab::Background);
    let role = host.pane("role");
    let person = host.pane("person");
    let all = vec![removed, hub, background, role, person];
    let names: Vec<_> = all.iter().map(|pane| pane.session_id.clone()).collect();
    recorder.adopt(all).await;
    ferryx_daemon::daemon::role_panes::RolePanes::beside(&daemon.service.remote_sessions_path)
        .write(&ferryx_daemon::daemon::role_panes::RolePaneRecord {
            session_id: "role".into(),
            role: ferryx_agent_control_proto::LaunchRole::Supervisor,
            agent: "claude".into(),
            conversation: None,
            pid: 1,
            started: None,
            ended: None,
            self_exits: 0,
            unknown_resumed: false,
        })
        .unwrap();

    daemon.service.settle_pending_restores().await;
    pass(GRACE * 3).await;
    assert_eq!(daemon.leaves(), [placed("main", "person")]);

    let tabs = names.iter().map(|id| tab(id, id)).collect();
    daemon.put(MAIN, tabs).await;
    daemon.put(MAIN, vec![]).await;
    pass(GRACE * 3).await;
    assert_eq!(daemon.leaves(), [placed("main", "person")]);
}

#[tokio::test(start_paused = true)]
async fn a_pane_is_placed_by_the_timer_once_the_layouts_can_be_written() {
    let host = Host::new();
    let daemon = host.start();
    let service = &daemon.service;
    service.pane_records.adopt(vec![host.pane("p")]).await;
    // A file cannot be renamed over a directory.
    let file = host.root.path().join(PANE_LAYOUTS_FILE_NAME);
    std::fs::create_dir(&file).unwrap();
    service.settle_pending_restores().await;
    // Tried after 10, 15 and 25 s.
    pass(Duration::from_secs(27)).await;
    assert_eq!(daemon.leaves(), NONE);
    assert_eq!(daemon.tab_of("p"), Some(PaneTab::Awaited));
    std::fs::remove_dir(&file).unwrap();
    pass(Duration::from_secs(17)).await;
    assert_eq!(daemon.leaves(), NONE, "the delay doubles");
    pass(Duration::from_secs(2)).await;
    assert_eq!(daemon.leaves(), [placed("main", "p")]);
    // Nothing waits any more.
    pass(Duration::from_secs(20 * 60)).await;
    assert_eq!(service.layout_for("ws", MAIN).revision, 1);
}

#[tokio::test(start_paused = true)]
async fn a_pane_of_an_unknown_project_is_placed_when_a_worktree_change_names_it() {
    let host = Host::new();
    let daemon = host.start();
    let service = &daemon.service;
    let mut record = host.pane("p");
    record.workspace_id = "later".into();
    record.worktree = Some(ferryx_worktree::WorktreeIdentity {
        ws_id: "later".into(),
        slug: "feat".into(),
    });
    service.pane_records.stage_spawned(record, None);
    service.pane_records.flush_blocking().unwrap();
    service.settle_pending_restores().await;
    // Tried after 10 and 15 s; the next try is due after 25 s.
    pass(Duration::from_secs(16)).await;
    assert_eq!(daemon.leaves(), NONE);

    let project = tempfile::tempdir().unwrap();
    git(project.path(), &["init"]);
    daemon
        ._server
        .handle_register_workspace("later", project.path().to_str().unwrap())
        .unwrap();
    let committed = |workspace: &str| {
        let worktree = serde_json::from_value(serde_json::json!({
            "workspaceId": workspace, "identity": null, "path": "/feat", "head": "",
            "branch": null, "bare": false, "detached": false, "locked": null,
            "prunable": null, "managed": true,
        }))
        .unwrap();
        let revision = ferryx_foundation::scoped_contracts::Epoch(1);
        service
            .workspace_service
            .worktree_committed(workspace, false, revision, &worktree);
    };
    committed("ws");
    pass(Duration::from_secs(1)).await;
    assert_eq!(
        daemon.leaves(),
        NONE,
        "another project says nothing of this one"
    );
    committed("later");
    pass(Duration::from_secs(1)).await;
    assert_eq!(daemon.leaves(), [placed("wt:feat", "p")]);
}

#[cfg(unix)]
mod running {
    use super::*;
    use ferryx_daemon::daemon::session_service::{MachineClose, SpawnOptions};
    use ferryx_foundation::scoped_contracts::Epoch;

    fn shell(daemon: &Daemon) {
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        daemon.service.set_test_shell_command(command);
    }

    async fn spawn(daemon: &Daemon) -> String {
        let options = SpawnOptions {
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
        };
        let request = uuid::Uuid::new_v4().to_string();
        let spawned = daemon.service.handle_spawn(&request, "ws", options, None);
        spawned.await.unwrap()
    }

    /// Starts the next daemon on `host` and lets it restore what it would.
    async fn restart(host: &Host) -> Daemon {
        let daemon = host.start();
        shell(&daemon);
        daemon.service.plan_pane_recovery(false, None).await;
        Arc::clone(&daemon.service).run_pane_restores().await;
        daemon
    }

    async fn close_removing_panes(daemon: &Daemon, id: &str) {
        daemon
            .service
            .close_machine(MachineClose {
                device: "phone",
                request: &uuid::Uuid::new_v4().to_string(),
                digest: "close",
                id,
                expected_epoch: Epoch(daemon.service.epoch),
                remove_panes: true,
                check: Arc::new(|| Ok(())),
            })
            .await
            .unwrap();
    }

    /// Processes need the real clock; only the waits for a grace period use a paused one.
    async fn pass_paused(time: Duration) {
        tokio::time::pause();
        pass(time).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn a_close_that_arrives_after_the_put_removes_the_tab_for_good() {
        let host = Host::new();
        let daemon = host.start();
        shell(&daemon);
        for returns_first in [false, true] {
            let id = spawn(&daemon).await;
            daemon.put(MAIN, vec![tab("desk", &id)]).await;
            // The phone saves its list at once; its close waits for a connection.
            daemon.put(MAIN, vec![]).await;
            if returns_first {
                pass_paused(GRACE * 2).await;
                assert_eq!(daemon.leaves(), [placed("main", &id)]);
            }
            close_removing_panes(&daemon, &id).await;
            pass_paused(GRACE * 6).await;
            assert_eq!(daemon.leaves(), NONE, "returns first: {returns_first}");
            // A window that has not heard of the close saves its older list.
            daemon.put(MAIN, vec![tab("desk", &id)]).await;
            pass_paused(GRACE * 6).await;
            assert_eq!(daemon.leaves(), NONE, "returns first: {returns_first}");
        }
    }

    #[tokio::test]
    async fn a_restored_pane_that_no_document_names_waits_for_a_tab() {
        let host = Host::new();
        let first = host.start();
        first.service.pane_records.adopt(vec![host.pane("p")]).await;
        drop(first);

        let second = restart(&host).await;
        let id = second.service.pane_records.current_id("p");
        assert_ne!(id, "p");
        assert_eq!(
            second.service.pane_records.get(&id).unwrap().state,
            PaneState::Running
        );
        assert_eq!(second.tab_of(&id), Some(PaneTab::Awaited));
        pass_paused(GRACE * 2).await;
        assert_eq!(second.leaves(), [placed("main", &id)]);
        second.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_pane_opened_again_by_retry_gets_a_tab() {
        let host = Host::new();
        let daemon = host.start();
        shell(&daemon);
        let mut parked = host.pane("p");
        parked.state = PaneState::NotRunning;
        daemon.service.pane_records.adopt(vec![parked]).await;
        daemon.service.retry_pane_restore("p").await.unwrap();
        let id = daemon.service.pane_records.current_id("p");
        assert_eq!(daemon.tab_of(&id), Some(PaneTab::Awaited));
        pass_paused(GRACE * 2).await;
        assert_eq!(daemon.leaves(), [placed("main", &id)]);
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_pane_that_ended_or_was_closing_at_a_crash_gets_no_tab() {
        let host = Host::new();
        let first = host.start();
        shell(&first);
        let closed = spawn(&first).await;
        first.service.pane_records.adopt(vec![host.pane("p")]).await;
        let tabs = vec![tab("closed", &closed), tab("closing", "p")];
        first.put(MAIN, tabs).await;
        first.put(MAIN, vec![]).await;
        first.service.handle_close(&closed).await.unwrap();
        let ticket = first.service.pane_records.begin("p", PaneState::Closing);
        // The daemon ends before the close does.
        std::mem::forget(ticket.await.unwrap());
        pass_paused(GRACE * 2).await;
        assert_eq!(first.leaves(), NONE);
        drop(first);
        let next = restart(&host).await;
        pass_paused(GRACE * 2).await;
        assert_eq!(next.leaves(), NONE);
    }

    #[tokio::test]
    async fn a_document_that_shows_a_live_session_without_a_record_is_not_evicted_for_a_tab() {
        let host = Host::new();
        let daemon = host.start();
        shell(&daemon);
        let service = &daemon.service;
        let live = spawn(&daemon).await;
        let id = live.clone();
        let Ok(()) = service
            .pane_continuity
            .update_records(move |file| {
                file.records.remove(&id);
                Ok::<_, Infallible>(())
            })
            .await
            .unwrap();
        assert!(service.pane_records.get(&live).is_none());
        let panes = ["shown", "tabless"].map(|id| host.pane(id));
        service.pane_records.adopt(panes.into()).await;
        let Ok(()) = service
            .pane_continuity
            .update_layouts_blocking(|file| {
                file.layouts = (0..MAX_LAYOUT_BUCKETS)
                    .map(|index| SharedLayout {
                        workspace_id: "ws".into(),
                        worktree_key: Some(format!("wt:{index}")),
                        revision: 1,
                        tabs: vec![tab("t", if index == 0 { &live } else { "shown" })],
                    })
                    .collect();
                Ok::<_, Infallible>(())
            })
            .unwrap();
        let full = service.pane_continuity.layouts();
        service.settle_pending_restores().await;
        pass_paused(GRACE * 3).await;
        assert_eq!(service.pane_continuity.layouts(), full);
        assert_eq!(daemon.tab_of("tabless"), Some(PaneTab::Awaited));
        service.handle_close(&live).await.unwrap();
    }
}

/// The key an installed desktop gives a folder whose identity it does not know: `ext:` and
/// `worktreePathDigest` of its `layoutSync.ts`.
fn digest_key(path: &Path) -> String {
    let hash = |seed: u32| {
        path.to_str()
            .unwrap()
            .encode_utf16()
            .fold(seed, |hash, unit| {
                (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193)
            })
    };
    format!("ext:{:08x}{:08x}", hash(0x811c_9dc5), hash(0x9e37_79b9))
}

impl Host {
    /// Adds a worktree on a branch of its own at `folder` and returns its path as Git lists it.
    fn worktree(&self, folder: &str) -> PathBuf {
        let repo = self.repo.path().canonicalize().unwrap();
        let (name, email) = ("user.name=a", "user.email=a@b");
        git(
            &repo,
            &[
                "-c",
                name,
                "-c",
                email,
                "commit",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
        let (path, branch) = (repo.join(folder), format!("b/{}", folder.replace('.', "")));
        git(
            &repo,
            &["worktree", "add", "-b", &branch, path.to_str().unwrap()],
        );
        path
    }

    fn pane_at(&self, session_id: &str, folder: &Path) -> PaneRecord {
        let mut pane = self.pane(session_id);
        pane.cwd = folder.to_string_lossy().into_owned();
        pane
    }
}

/// The tab the daemon gives a pane.
fn owners_tab(session_id: &str) -> SharedTab {
    let mut given = tab(&format!("tab:owner-{session_id}"), session_id);
    given.pane_tree = Some(SharedPane::leaf(
        format!("pane:owner-{session_id}"),
        session_id,
    ));
    given
}

fn web(id: &str) -> SharedTab {
    serde_json::from_value(serde_json::json!({
        "id": id, "kind": "browser", "label": id, "pinned": false, "paneTree": null,
        "content": { "paneKind": "browser", "url": "https://a.test/" },
    }))
    .unwrap()
}

/// A tab named by a person, with two panes beside each other.
fn named_split(id: &str, first: &str, second: &str) -> SharedTab {
    let mut split = tab(id, first);
    split.label = "Build".into();
    split.pane_tree = Some(
        serde_json::from_value(serde_json::json!({
            "type": "split", "direction": "horizontal", "ratio": 0.3,
            "first": SharedPane::leaf(format!("{id}-1"), first),
            "second": SharedPane::leaf(format!("{id}-2"), second),
        }))
        .unwrap(),
    );
    split
}

#[tokio::test(start_paused = true)]
async fn folders_with_one_slug_have_a_document_each() {
    let host = Host::new();
    let daemon = host.start();
    let own = host.worktree(".ferryx-worktrees/ws/feat");
    let other = host.worktree(".ferryx-worktrees/old/feat");
    let ssh = host.worktree(".orca-worktrees/wt-feat");
    let panes = [("a", &own), ("b", &other), ("c", &ssh)].map(|(id, at)| host.pane_at(id, at));
    daemon.service.pane_records.adopt(panes.into()).await;
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    let mut leaves = daemon.leaves();
    leaves.sort_by(|a, b| a.2.cmp(&b.2));
    assert_eq!(
        leaves,
        [
            placed("wt:feat", "a"),
            placed(&digest_key(&other), "b"),
            placed(&digest_key(&ssh), "c")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_slug_no_key_can_hold_has_the_document_of_its_folder() {
    let host = Host::new();
    let daemon = host.start();
    for (id, slug) in [("s", "fix/login"), ("k", "\u{b85c}\u{adf8}\u{c778}")] {
        let folder = host.worktree(&format!(".ferryx-worktrees/ws/{slug}"));
        let key = digest_key(&folder);
        assert!(validate_shared_worktree_key(&key));
        // One pane is known by its folder, the other by the worktree it was opened in.
        let mut opened = host.pane_at(&format!("{id}2"), host.repo.path());
        opened.worktree = Some(WorktreeIdentity {
            ws_id: "ws".into(),
            slug: slug.into(),
        });
        let panes = vec![host.pane_at(id, &folder), opened];
        daemon.service.pane_records.adopt(panes).await;
        daemon.service.settle_pending_restores().await;
        pass(GRACE * 2).await;
        let tabs = daemon.service.layout_for("ws", Some(&key)).tabs;
        assert_eq!(tabs.len(), 2, "{slug}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_document_an_installed_version_kept_for_a_managed_worktree_joins_its_own() {
    let host = Host::new();
    let folder = host.worktree(".ferryx-worktrees/ws/feat");
    let old = digest_key(&folder);
    let first = host.start();
    let panes = ["p", "q", "x"].map(|id| host.pane_at(id, &folder));
    first.service.pane_records.adopt(panes.clone().into()).await;
    let stored = |key: &str, revision, tabs| SharedLayout {
        workspace_id: "ws".into(),
        worktree_key: Some(key.into()),
        revision,
        tabs,
    };
    let split = named_split("split", "p", "q");
    let documents = vec![
        stored(&old, 9, vec![split.clone(), web("w"), tab("x", "x")]),
        stored(
            "wt:feat",
            2,
            vec![owners_tab("p"), web("here"), tab("x", "x")],
        ),
    ];
    let Ok(()) = first
        .service
        .pane_continuity
        .update_layouts_blocking(|file| {
            file.layouts = documents;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    drop(first);

    for _ in 0..2 {
        let daemon = host.start();
        daemon
            .service
            .pane_records
            .adopt(panes.clone().into())
            .await;
        daemon.service.settle_pending_restores().await;
        pass(GRACE * 2).await;
        // Later than both, so a client of either document reads it.
        let joined = stored(
            "wt:feat",
            10,
            vec![web("here"), tab("x", "x"), split.clone(), web("w")],
        );
        assert_eq!(daemon.service.pane_continuity.layouts().layouts, [joined]);
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_desktop_shares_the_document_of_a_managed_worktree() {
    let host = Host::new();
    let folder = host.worktree(".ferryx-worktrees/ws/feat");
    let old = digest_key(&folder);
    let daemon = host.start();
    let panes = ["p", "q"].map(|id| host.pane_at(id, &folder));
    daemon.service.pane_records.adopt(panes.into()).await;
    daemon.put(Some("wt:feat"), vec![owners_tab("p")]).await;

    // It reads and writes under the key it knows.
    let read = daemon.service.read_layout("ws", Some(&old)).await.unwrap();
    assert_eq!(
        (read.worktree_key.as_deref(), read.revision),
        (Some(&*old), 1)
    );
    assert_eq!(read.tabs, [owners_tab("p")]);
    let split = named_split("split", "p", "q");
    let refused = daemon
        .service
        .put_layout_for("ws", Some(&old), 0, vec![])
        .await;
    let Err(LayoutPutError::Conflict(current)) = refused else {
        panic!("a base it never read must be refused");
    };
    assert_eq!(current, read);
    let written = daemon
        .service
        .put_layout_for("ws", Some(&old), 1, vec![split.clone()])
        .await
        .unwrap();
    assert_eq!(
        (written.worktree_key.as_deref(), written.revision),
        (Some(&*old), 2)
    );
    let stored = daemon.service.pane_continuity.layouts();
    assert_eq!(stored.layouts.len(), 1);
    assert_eq!(
        daemon.service.layout_for("ws", Some("wt:feat")).tabs,
        [split]
    );
    let waited = daemon
        .service
        .await_layout("ws", Some(&old), 1, &[], GRACE)
        .await
        .unwrap();
    assert_eq!(waited, written);
}

#[tokio::test(start_paused = true)]
async fn a_document_of_no_listed_worktree_takes_no_tab_from_one_people_see() {
    let host = Host::new();
    let daemon = host.start();
    let side = Some("wt:side");
    let gone = Some("ext:0123456789abcdef");
    let panes = ["p", "other"].map(|id| host.pane(id));
    daemon.service.pane_records.adopt(panes.into()).await;
    daemon.put(gone, vec![tab("desk", "p")]).await;
    daemon
        .put(side, vec![owners_tab("p"), tab("o", "other")])
        .await;
    daemon
        .put(gone, vec![tab("desk", "p"), tab("again", "p")])
        .await;
    let shown = || {
        let leaves = daemon.leaves();
        leaves
            .into_iter()
            .filter(|(key, _, id)| key == "wt:side" && id == "p")
            .count()
    };
    assert_eq!(shown(), 1);
    // Nobody can open that document, so a pane it alone names gets a tab.
    daemon.put(side, vec![tab("o", "other")]).await;
    pass(GRACE * 2).await;
    assert_eq!(shown(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_folder_under_another_id_takes_the_document_an_older_daemon_kept_under_its_slug() {
    let host = Host::new();
    let folder = host.worktree(".ferryx-worktrees/old/feat");
    let first = host.start();
    first.write_documents(1, 4, &["p"]);
    let Ok(()) = first
        .service
        .pane_continuity
        .update_layouts_blocking(|file| {
            file.layouts[0].worktree_key = Some("wt:feat".into());
            Ok::<_, Infallible>(())
        })
        .unwrap();
    drop(first);
    let daemon = host.start();
    daemon
        .service
        .pane_records
        .adopt(vec![host.pane_at("p", &folder)])
        .await;
    daemon.service.settle_pending_restores().await;
    pass(GRACE * 2).await;
    assert_eq!(daemon.leaves(), [leaf(&digest_key(&folder), "p", "p")]);
}
