//! The owner daemon's view documents: worktree order and pane marks. Marks are driven through the
//! real agent event bus and awaited through the long-poll, never by timing.
use crate::daemon::server::DaemonServer;
use crate::remote::machine_protocol::{PaneMark, PaneMarkRead, PaneMarkState, WorkspaceView};
use ferryx_agent_control::events::ObservationDraft;
use ferryx_agent_control::{AgentControlState, AgentStateSource, AgentTier};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneContinuityStore, PaneKind, PaneRecord, PaneState,
};
use ferryx_daemon::daemon::pane_continuity::view::model_holds_order;
use ferryx_daemon::daemon::protocol::{DaemonRequest, DaemonResponse};
use ferryx_daemon::daemon::session_service::ViewPutError;
use ferryx_daemon::remote::machine_protocol::{SharedPane, SharedTab};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const BOUND: Duration = Duration::from_secs(10);

/// A daemon whose durable files live in `root`, with no supervisor hub holding any order.
fn daemon_in(root: &Path) -> DaemonServer {
    let server = DaemonServer::new_with_paths(Some(root.join("config")), Some(root.join("auth")));
    hub_holds(&server, false);
    server
}

fn hub_holds(server: &DaemonServer, held: bool) {
    server
        .session_service()
        .workspace_views
        .set_lane_order_holder(Arc::new(move |_| Box::pin(async move { held })));
}

fn tab(leaf: &str, session: &str) -> SharedTab {
    SharedTab {
        content: None,
        id: format!("tab-{leaf}"),
        kind: "terminal".into(),
        label: leaf.into(),
        pinned: false,
        pane_tree: Some(SharedPane::leaf(leaf, session)),
    }
}

async fn publish_layout(server: &DaemonServer, base: u64, tabs: Vec<SharedTab>) {
    server
        .session_service()
        .put_layout_for("ws", None, base, tabs)
        .await
        .expect("layout saved");
}

fn observe(server: &DaemonServer, session: &str, state: AgentControlState, prompt: Option<&str>) {
    server
        .remote_state()
        .agent_events
        .publish(ObservationDraft {
            session_id: session.into(),
            state,
            state_source: AgentStateSource::Provider,
            tier: AgentTier::Native,
            prompt_id: prompt.map(str::to_owned),
            kind: None,
            screen_revision: None,
            workspace_id: Some("ws".into()),
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
}

fn finish_a_turn(server: &DaemonServer, session: &str) {
    observe(server, session, AgentControlState::Working, None);
    observe(server, session, AgentControlState::Idle, None);
}

/// Long-polls until the document satisfies `wanted`.
async fn view_where(
    server: &DaemonServer,
    wanted: impl Fn(&WorkspaceView) -> bool,
) -> WorkspaceView {
    let views = &server.session_service().workspace_views;
    tokio::time::timeout(BOUND, async {
        let mut view = views.view("ws").await;
        while !wanted(&view) {
            view = views.wait_view("ws", view.revision, BOUND).await;
        }
        view
    })
    .await
    .expect("the view reached the expected state")
}

fn mark<'a>(view: &'a WorkspaceView, leaf: &str) -> Option<&'a PaneMark> {
    view.marks.iter().find(|mark| mark.leaf_id == leaf)
}

fn has_episode(view: &WorkspaceView, leaf: &str, episode: &str) -> bool {
    mark(view, leaf).is_some_and(|mark| mark.episode_id == episode)
}

fn read_of(leaf: &str, episode: &str) -> Vec<PaneMarkRead> {
    vec![PaneMarkRead {
        leaf_id: leaf.into(),
        episode_id: episode.into(),
    }]
}

fn order(keys: &[&str]) -> Option<Vec<String>> {
    Some(keys.iter().map(|key| (*key).to_owned()).collect())
}

#[tokio::test]
async fn workspace_view_order_and_marks_survive_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let before = {
        let server = daemon_in(root.path());
        publish_layout(&server, 0, vec![tab("leaf-1", "s1")]).await;
        finish_a_turn(&server, "s1");
        let marked = view_where(&server, |view| mark(view, "leaf-1").is_some()).await;
        server
            .session_service()
            .workspace_views
            .put("ws", marked.revision, order(&["wt:b", "main"]), Vec::new())
            .await
            .expect("order saved")
    };
    let restarted = daemon_in(root.path());
    let after = restarted.session_service().workspace_views.view("ws").await;
    assert_eq!(after, before);
    assert_eq!(after.worktree_order, order(&["wt:b", "main"]));
    let mark = mark(&after, "leaf-1").expect("the unread mark is kept");
    assert_eq!((mark.state, mark.read_at), (PaneMarkState::Unread, None));
}

#[tokio::test]
async fn workspace_view_change_invalidates_inventory_once() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    let service = server.session_service();
    let mut events = service.workspace_service.machine_events.subscribe();
    service
        .workspace_views
        .put("ws", 0, order(&["main"]), Vec::new())
        .await
        .expect("order saved");
    // Published by the write itself, before it returns; a refused write adds nothing.
    let event = events.try_recv().expect("an invalidation");
    assert_eq!(event["type"], "inventoryInvalidated");
    assert!(service
        .workspace_views
        .put("ws", 0, order(&["wt:a"]), Vec::new())
        .await
        .is_err());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn workspace_view_conflict_returns_the_current_document() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    let views = &server.session_service().workspace_views;
    let current = views
        .put("ws", 0, order(&["main"]), Vec::new())
        .await
        .expect("first write");
    let refused = views.put("ws", 0, order(&["wt:other"]), Vec::new()).await;
    assert_eq!(refused, Err(ViewPutError::Conflict(current.clone())));
    assert_eq!(views.view("ws").await, current);
}

#[tokio::test]
async fn workspace_view_stale_episode_does_not_clear_a_newer_mark() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    publish_layout(&server, 0, vec![tab("leaf-1", "s1")]).await;
    observe(&server, "s1", AgentControlState::Blocked, Some("p1"));
    let first = view_where(&server, |view| has_episode(view, "leaf-1", "prompt:p1")).await;
    assert_eq!(
        mark(&first, "leaf-1").unwrap().state,
        PaneMarkState::NeedsInput
    );
    observe(&server, "s1", AgentControlState::Working, None);
    observe(&server, "s1", AgentControlState::Blocked, Some("p2"));
    let second = view_where(&server, |view| has_episode(view, "leaf-1", "prompt:p2")).await;

    let views = &server.session_service().workspace_views;
    let after_stale = views
        .put("ws", second.revision, None, read_of("leaf-1", "prompt:p1"))
        .await
        .expect("an old read is accepted and changes nothing");
    assert_eq!(after_stale, second);
    assert_eq!(mark(&after_stale, "leaf-1").unwrap().read_at, None);

    let after_read = views
        .put("ws", second.revision, None, read_of("leaf-1", "prompt:p2"))
        .await
        .expect("read saved");
    assert!(mark(&after_read, "leaf-1").unwrap().read_at.is_some());
}

/// A layout or record tick reads the newest state while older observations are still queued;
/// those must not take the newer mark away and bring it back unread.
#[tokio::test]
async fn workspace_view_queued_observations_never_undo_a_newer_reading() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    publish_layout(&server, 0, vec![tab("leaf-1", "s1"), tab("leaf-2", "s2")]).await;
    observe(&server, "s1", AgentControlState::Blocked, Some("p1"));
    let first = view_where(&server, |view| has_episode(view, "leaf-1", "prompt:p1")).await;

    // No await until the tick: on this current-thread runtime the follower finds all of it at
    // once, and takes the tick before the queued observations.
    observe(&server, "s1", AgentControlState::Working, None);
    observe(&server, "s1", AgentControlState::Blocked, Some("p2"));
    server
        .session_service()
        .layout_generation
        .send_modify(|generation| *generation = generation.wrapping_add(1));
    let second = view_where(&server, |view| has_episode(view, "leaf-1", "prompt:p2")).await;
    assert_eq!(second.revision, first.revision + 1);
    let views = &server.session_service().workspace_views;
    let read = views
        .put("ws", second.revision, None, read_of("leaf-1", "prompt:p2"))
        .await
        .expect("queued observations change nothing, so the base revision holds");

    // Queued behind the stale ones, so its mark proves they have been handled.
    finish_a_turn(&server, "s2");
    let last = view_where(&server, |view| mark(view, "leaf-2").is_some()).await;
    assert_eq!(last.revision, read.revision + 1);
    assert_eq!(mark(&last, "leaf-1"), mark(&read, "leaf-1"));
}

#[tokio::test]
async fn workspace_view_marks_a_turn_that_finished_before_the_next_one_started() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    publish_layout(&server, 0, vec![tab("leaf-1", "s1")]).await;
    // No await in between: on this current-thread runtime the follower reads only `Working`.
    finish_a_turn(&server, "s1");
    observe(&server, "s1", AgentControlState::Working, None);
    let view = view_where(&server, |view| mark(view, "leaf-1").is_some()).await;
    let mark = mark(&view, "leaf-1").unwrap();
    assert_eq!(mark.state, PaneMarkState::Unread);
    assert!(mark.episode_id.starts_with("done:"));
    assert_eq!(mark.read_at, None);
}

#[tokio::test]
async fn workspace_view_answered_prompt_clears_needs_input() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    publish_layout(&server, 0, vec![tab("leaf-1", "s1")]).await;
    observe(&server, "s1", AgentControlState::Blocked, Some("p1"));
    view_where(&server, |view| mark(view, "leaf-1").is_some()).await;
    observe(&server, "s1", AgentControlState::Working, None);
    view_where(&server, |view| mark(view, "leaf-1").is_none()).await;
}

#[tokio::test]
async fn workspace_view_marks_a_leaf_published_after_the_agent_finished() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    finish_a_turn(&server, "s1");
    publish_layout(&server, 0, vec![tab("leaf-1", "s1")]).await;
    let view = view_where(&server, |view| mark(view, "leaf-1").is_some()).await;
    assert_eq!(mark(&view, "leaf-1").unwrap().state, PaneMarkState::Unread);
}

#[tokio::test]
async fn workspace_view_mark_leaves_with_its_pane() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    publish_layout(&server, 0, vec![tab("leaf-1", "s1"), tab("leaf-2", "s2")]).await;
    finish_a_turn(&server, "s1");
    finish_a_turn(&server, "s2");
    view_where(&server, |view| view.marks.len() == 2).await;

    // The pane leaves the layout.
    publish_layout(&server, 1, vec![tab("leaf-1", "s1")]).await;
    view_where(&server, |view| {
        mark(view, "leaf-2").is_none() && mark(view, "leaf-1").is_some()
    })
    .await;

    // The pane is recorded closed while a layout still names it.
    let recorder = Arc::clone(&server.session_service().pane_records);
    recorder.stage(PaneRecord {
        session_id: "s1".into(),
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
        account_id: None,
        client_request_id: "request-s1".into(),
        processes: Vec::new(),
        state: PaneState::Running,
        continuity: PaneContinuity::default(),
        attempts: 0,
        last_attempt_at_ms: None,
        replacement_id: None,
        recovered_from: None,
        exit_code: None,
        reason: None,
        updated_at_ms: 1,
        shell: None,
    });
    recorder.close_absent("s1").await.expect("close recorded");
    view_where(&server, |view| view.marks.is_empty()).await;
}

/// A handover that fails reopens the writes and announces nothing else, so the follower has to
/// save the refused mark by itself.
#[tokio::test]
async fn workspace_view_refused_mark_is_saved_once_writes_reopen() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    publish_layout(&server, 0, vec![tab("leaf-1", "s1")]).await;
    let service = server.session_service();
    let before = service.workspace_views.view("ws").await;

    // Paused time passes only when every task and blocking write is done, so this long-poll
    // cannot end before the follower was refused.
    tokio::time::pause();
    service.pane_continuity.set_writes_closed(true);
    finish_a_turn(&server, "s1");
    let refused = service
        .workspace_views
        .wait_view("ws", before.revision, BOUND)
        .await;
    assert_eq!(refused, before);

    service.pane_continuity.set_writes_closed(false);
    let saved = view_where(&server, |view| mark(view, "leaf-1").is_some()).await;
    let on_disk = PaneContinuityStore::load(root.path()).views();
    assert_eq!(on_disk.views["ws"].marks, saved.marks);
}

#[tokio::test]
async fn workspace_view_hub_owned_workspace_serves_no_order() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    let views = &server.session_service().workspace_views;
    let stored = views
        .put("ws", 0, order(&["main"]), Vec::new())
        .await
        .expect("write before the hub took over");
    hub_holds(&server, true);
    let served = views.view("ws").await;
    assert_eq!(served.worktree_order, None);
    assert_eq!(served.revision, stored.revision);
    let refused = views
        .put("ws", stored.revision, order(&["wt:a"]), Vec::new())
        .await;
    assert_eq!(refused, Err(ViewPutError::HubOwnsOrder(served)));
    // Reads are still the owner daemon's to record.
    assert!(views
        .put("ws", stored.revision, None, Vec::new())
        .await
        .is_ok_and(|view| view.worktree_order.is_none()));
    hub_holds(&server, false);
    assert_eq!(views.view("ws").await, stored);
}

#[test]
fn workspace_view_hub_model_names_plain_and_qualified_workspaces() {
    let model = serde_json::json!({"sections": [
        {"workspaceId": "mac~alpha", "rows": [{"worktreeKey": "w:mac~alpha/one"}]},
        {"workspaceId": "group", "rows": [{"worktreeKey": "p:mac~beta//repo"}]},
        {"workspaceId": "empty", "rows": []},
    ]});
    assert!(model_holds_order(&model, "alpha"));
    assert!(model_holds_order(&model, "beta"));
    assert!(!model_holds_order(&model, "empty"));
    assert!(!model_holds_order(&model, "gamma"));
}

#[tokio::test]
async fn workspace_view_invalid_key_refused() {
    let root = tempfile::tempdir().unwrap();
    let server = daemon_in(root.path());
    let views = &server.session_service().workspace_views;
    for keys in [
        &["/home/user/repo"][..],
        &["wt:../x"],
        &["main", "main"],
        &[""],
    ] {
        assert_eq!(
            views.put("ws", 0, order(keys), Vec::new()).await,
            Err(ViewPutError::Invalid),
            "{keys:?}"
        );
    }
    assert_eq!(
        views.put("ws", 0, None, read_of("", "done:1")).await,
        Err(ViewPutError::Invalid)
    );
    assert_eq!(views.view("ws").await, WorkspaceView::empty("ws"));
}

async fn exchange(server: &Arc<DaemonServer>, request: DaemonRequest) -> DaemonResponse {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let handler = Arc::clone(server);
    let serving = tokio::spawn(async move { handler.handle_client(server_side).await });
    let (read_half, mut write_half) = tokio::io::split(client);
    let mut frame = serde_json::to_value(&request).unwrap();
    if let (Some(token), serde_json::Value::Object(map)) = (server.transport_token(), &mut frame) {
        map.insert("token".into(), token.into());
    }
    write_half
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(BOUND, BufReader::new(read_half).read_line(&mut line))
        .await
        .expect("the daemon answers")
        .unwrap();
    drop(write_half);
    serving.abort();
    serde_json::from_str(line.trim()).unwrap()
}

#[tokio::test]
async fn workspace_view_local_requests_write_conflict_and_read() {
    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(daemon_in(root.path()));
    let put = |keys: &[&str]| DaemonRequest::WorkspaceViewPut {
        workspace_id: "ws".into(),
        base_revision: 0,
        worktree_order: order(keys),
        read: Vec::new(),
    };
    let DaemonResponse::WorkspaceViewOk { view } = exchange(&server, put(&["main"])).await else {
        panic!("the write is accepted");
    };
    assert_eq!(view.revision, 1);
    let DaemonResponse::WorkspaceViewConflict { view: current } =
        exchange(&server, put(&["wt:a"])).await
    else {
        panic!("a stale base is a conflict");
    };
    assert_eq!(current, view);
    let DaemonResponse::WorkspaceViewOk { view: read } = exchange(
        &server,
        DaemonRequest::WorkspaceViewGet {
            workspace_id: "ws".into(),
            after_revision: Some(0),
        },
    )
    .await
    else {
        panic!("a long-poll past revision 0 answers at once");
    };
    assert_eq!(read, view);
}
