//! The plan a start makes for the panes of an earlier daemon.
use ferryx_daemon::daemon::pane_continuity::generation::OLDER_VERSION_RAN;
use ferryx_daemon::daemon::pane_continuity::records::SpawnedPane;
use ferryx_daemon::daemon::pane_continuity::recovery::{
    QueuedRestore, REASON_AGENT_NOT_RESUMABLE, REASON_ATTEMPTS_EXHAUSTED, REASON_ENDED_AT_SHUTDOWN,
    REASON_PROCESS_SURVIVED, REASON_WORKSPACE_MISSING, REASON_WORKTREE_MISSING,
};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneKind, PaneProcess, PaneRecord, PaneRecordsHeader, PaneState,
};
use ferryx_daemon::daemon::protocol::{
    AgentProviderSession, AgentProviderSessionKey, PaneContinuityState, TerminalStartup,
};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::DaemonSessionService;
use ferryx_daemon::remote::machine_protocol::{
    SharedLayout, SharedPane, SharedPaneDirection, SharedTab, SharedTabContent,
};
use ferryx_worktree::WorktreeIdentity;
use std::{convert::Infallible, path::Path, sync::Arc};

/// One state directory and repository that successive daemons start from.
struct Host {
    root: tempfile::TempDir,
    repo: tempfile::TempDir,
}

struct Daemon {
    service: Arc<DaemonSessionService>,
    _server: DaemonServer,
}

impl Host {
    fn new() -> Self {
        let repo = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .arg("init")
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(init.status.success());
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

    fn pane(&self, session_id: &str) -> PaneRecord {
        pane(session_id, self.repo.path())
    }
}

fn pane(session_id: &str, cwd: &Path) -> PaneRecord {
    SpawnedPane {
        session_id,
        workspace_id: "ws",
        worktree: None,
        cwd: cwd.to_string_lossy().into_owned(),
        size: (80, 24),
        client_request_id: session_id,
        account_id: None,
        startup: None,
        pid: None,
        restore: None,
    }
    .into_record()
}

fn conversation(id: &str) -> AgentProviderSession {
    AgentProviderSession {
        launcher: None,
        key: AgentProviderSessionKey::SessionId,
        id: id.into(),
        transcript_path: None,
    }
}

fn split(leaves: Vec<SharedPane>) -> SharedPane {
    let mut leaves = leaves.into_iter().rev();
    let mut tree = leaves.next().expect("a leaf");
    for leaf in leaves {
        tree = SharedPane::Split {
            direction: SharedPaneDirection::Horizontal,
            ratio: 0.5,
            first: Box::new(leaf),
            second: Box::new(tree),
        };
    }
    tree
}

fn tabs(sessions: &[&str]) -> Vec<SharedTab> {
    vec![SharedTab {
        content: None,
        id: "tab".into(),
        kind: "terminal".into(),
        label: "tab".into(),
        pinned: false,
        pane_tree: Some(split(
            sessions
                .iter()
                .map(|id| SharedPane::leaf(format!("leaf-{id}"), *id))
                .collect(),
        )),
    }]
}

fn sessions(layout: &SharedLayout) -> Vec<String> {
    fn walk(pane: &SharedPane, found: &mut Vec<String>) {
        match pane {
            SharedPane::Leaf {
                backend_session_id, ..
            } => found.push(backend_session_id.clone()),
            SharedPane::Split { first, second, .. } => {
                walk(first, found);
                walk(second, found);
            }
        }
    }
    let mut found = Vec::new();
    for tree in layout.tabs.iter().filter_map(|tab| tab.pane_tree.as_ref()) {
        walk(tree, &mut found);
    }
    found
}

impl Daemon {
    async fn seed(&self, records: Vec<PaneRecord>) {
        self.service
            .pane_continuity
            .update_records(move |file| {
                for record in records {
                    file.records.insert(record.session_id.clone(), record);
                }
                Ok::<_, Infallible>(())
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn publish(&self, tabs: Vec<SharedTab>) {
        self.service.put_layout("ws", 0, tabs).await.unwrap();
    }

    async fn plan(&self) -> Vec<QueuedRestore> {
        self.plan_after(false, PaneRecordsHeader::default()).await
    }

    async fn plan_after(&self, handover: bool, previous: PaneRecordsHeader) -> Vec<QueuedRestore> {
        self.service
            .plan_pane_recovery(handover, Some(previous))
            .await;
        std::iter::from_fn(|| self.service.recovery.take_next()).collect()
    }

    fn record(&self, session_id: &str) -> PaneRecord {
        self.service.pane_continuity.records().records[session_id].clone()
    }

    fn replacement(&self, session_id: &str) -> String {
        self.record(session_id)
            .replacement_id
            .expect("the pane was replaced")
    }

    fn layout(&self) -> SharedLayout {
        self.service.layout("ws")
    }
}

fn continuity(record: &PaneRecord) -> (PaneState, PaneContinuityState, Option<&str>) {
    (
        record.state,
        record.continuity.state,
        record.continuity.reason.as_deref(),
    )
}

#[tokio::test]
async fn two_lost_panes_and_one_closed_pane_give_two_replacements() {
    let host = Host::new();
    let daemon = host.start();
    let mut closed = host.pane("closed");
    closed.state = PaneState::Closed;
    daemon
        .seed(vec![host.pane("a"), host.pane("b"), closed])
        .await;
    daemon.publish(tabs(&["a", "closed", "b"])).await;

    let queued = daemon.plan().await;

    let (a, b) = (daemon.replacement("a"), daemon.replacement("b"));
    let ids: Vec<_> = queued.iter().map(|q| q.restore.session_id.clone()).collect();
    assert_eq!(ids, [a.clone(), b.clone()]);
    assert_eq!(queued[0].restore.recovered_from, "a");
    assert!(queued[0].startup.is_none());
    assert_eq!(
        continuity(&daemon.record(&a)),
        (PaneState::Restoring, PaneContinuityState::Restoring, None)
    );
    assert_eq!(daemon.layout().revision, 2);
    assert_eq!(sessions(&daemon.layout()), [a, b]);
}

#[tokio::test]
async fn a_standalone_tab_survives_the_recovery_layout_rewrite() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    let file = SharedTab {
        content: Some(SharedTabContent {
            pane_kind: "file".into(),
            url: None,
            file_rel_path: Some("src/main.rs".into()),
            dag_run_id: None,
            host_id: None,
        }),
        id: "file".into(),
        kind: "file".into(),
        label: "main.rs".into(),
        pinned: false,
        pane_tree: None,
    };
    let mut published = tabs(&["a"]);
    published.push(file.clone());
    daemon.publish(published).await;

    daemon.plan().await;

    assert_eq!(daemon.layout().revision, 2);
    assert_eq!(daemon.layout().tabs.get(1), Some(&file));
}

#[tokio::test]
async fn a_lost_agent_pane_is_queued_with_its_resume_startup() {
    let host = Host::new();
    let daemon = host.start();
    let mut agent = host.pane("agent");
    agent.kind = PaneKind::Agent;
    agent.agent_type = Some("claude".into());
    agent.provider_session = Some(conversation("conversation-1"));
    let mut unproven = host.pane("unproven");
    unproven.kind = PaneKind::Agent;
    unproven.agent_type = Some("claude".into());
    daemon.seed(vec![agent, unproven]).await;

    let queued = daemon.plan().await;

    assert_eq!(queued.len(), 1);
    assert!(matches!(
        &queued[0].startup,
        Some(TerminalStartup::AgentResume { provider_session, .. })
            if provider_session.id == "conversation-1"
    ));
    assert_eq!(
        continuity(&daemon.record("unproven")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_AGENT_NOT_RESUMABLE)
        )
    );
}

#[tokio::test]
async fn a_pane_that_exited_zero_leaves_the_layout_even_at_shutdown() {
    let host = Host::new();
    let daemon = host.start();
    let mut done = host.pane("done");
    done.state = PaneState::Exited;
    done.exit_code = Some(0);
    done.updated_at_ms = 100_000;
    daemon.seed(vec![done, host.pane("lost")]).await;
    daemon.publish(tabs(&["done", "lost"])).await;

    let previous = PaneRecordsHeader {
        stopping_at_ms: Some(100_500),
        ..Default::default()
    };
    daemon.plan_after(false, previous).await;

    assert_eq!(daemon.record("done").state, PaneState::Exited);
    assert_eq!(sessions(&daemon.layout()), [daemon.replacement("lost")]);
}

#[tokio::test]
async fn a_signal_exit_just_before_shutdown_is_interrupted_and_not_restored() {
    let host = Host::new();
    let daemon = host.start();
    let mut signalled = host.pane("signalled");
    signalled.state = PaneState::Exited;
    signalled.updated_at_ms = 100_000;
    let mut long_before = host.pane("early");
    long_before.state = PaneState::Exited;
    long_before.exit_code = Some(1);
    long_before.updated_at_ms = 40_000;
    daemon.seed(vec![signalled, long_before]).await;
    daemon.publish(tabs(&["signalled", "early"])).await;

    let previous = PaneRecordsHeader {
        stopping_at_ms: Some(101_000),
        ..Default::default()
    };
    let queued = daemon.plan_after(false, previous).await;

    assert!(queued.is_empty());
    assert_eq!(
        continuity(&daemon.record("signalled")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_ENDED_AT_SHUTDOWN)
        )
    );
    assert_eq!(sessions(&daemon.layout()), ["signalled"]);
}

#[tokio::test]
async fn a_surviving_process_and_an_older_version_gap_are_never_restored() {
    let host = Host::new();
    let daemon = host.start();
    let mut survivor = host.pane("survivor");
    survivor.processes = vec![PaneProcess {
        pid: std::process::id(),
        start_time: ferryx_foundation::util::process_start_time(std::process::id()),
    }];
    let mut rolled_back = host.pane("rolledBack");
    rolled_back.continuity = PaneContinuity {
        state: PaneContinuityState::Interrupted,
        reason: Some(OLDER_VERSION_RAN.into()),
    };
    daemon.seed(vec![survivor, rolled_back]).await;

    assert!(daemon.plan().await.is_empty());

    assert_eq!(
        continuity(&daemon.record("survivor")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_PROCESS_SURVIVED)
        )
    );
    assert_eq!(
        continuity(&daemon.record("rolledBack")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(OLDER_VERSION_RAN)
        )
    );
}

#[tokio::test]
async fn a_crash_between_the_two_writes_ends_like_an_uninterrupted_boot() {
    let host = Host::new();
    let first = host.start();
    first.seed(vec![host.pane("a"), host.pane("b")]).await;
    first.publish(tabs(&["a", "b"])).await;
    let before = first.layout();
    first.plan().await;
    let uninterrupted = first.layout();
    // The state a kill after the records write leaves: new records, old layouts.
    first
        .service
        .pane_continuity
        .update_layouts(move |file| {
            file.layouts = vec![before];
            Ok::<_, Infallible>(())
        })
        .await
        .unwrap()
        .unwrap();
    drop(first);

    let second = host.start();
    let queued = second.plan().await;

    assert_eq!(second.layout(), uninterrupted);
    assert_eq!(queued.len(), 2);
}

#[tokio::test]
async fn a_restoring_pane_keeps_its_id_until_a_process_may_have_started() {
    let host = Host::new();
    let first = host.start();
    first.seed(vec![host.pane("a")]).await;
    first.publish(tabs(&["a"])).await;
    first.plan().await;
    let planned = first.replacement("a");
    drop(first);

    let second = host.start();
    let queued = second.plan().await;
    assert_eq!(queued[0].restore.session_id, planned);
    assert_eq!(second.layout().revision, 2);
    let mut attempted = second.record(&planned);
    attempted.attempts = 1;
    attempted.last_attempt_at_ms = Some(attempted.updated_at_ms);
    second.seed(vec![attempted]).await;
    drop(queued);
    drop(second);

    let third = host.start();
    let queued = third.plan().await;
    let latest = third.replacement(&planned);
    assert_eq!(third.replacement("a"), latest, "the chain collapses");
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].restore.attempts, 1);
    assert_eq!(sessions(&third.layout()), [latest]);
}

#[tokio::test]
async fn two_attempts_that_did_not_survive_leave_the_pane_failed() {
    let host = Host::new();
    let daemon = host.start();
    let mut crashing = host.pane("crashing");
    crashing.attempts = 2;
    crashing.last_attempt_at_ms = Some(crashing.updated_at_ms);
    daemon.seed(vec![crashing]).await;

    assert!(daemon.plan().await.is_empty());

    assert_eq!(
        continuity(&daemon.record("crashing")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Failed,
            Some(REASON_ATTEMPTS_EXHAUSTED)
        )
    );
}

#[tokio::test]
async fn a_missing_worktree_or_workspace_fails_the_pane() {
    let host = Host::new();
    let daemon = host.start();
    let mut tree = host.pane("tree");
    tree.worktree = Some(WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "gone".into(),
    });
    tree.cwd = host.repo.path().join("gone").to_string_lossy().into_owned();
    let mut orphaned = host.pane("workspace");
    orphaned.workspace_id = "unregistered".into();
    daemon.seed(vec![tree, orphaned]).await;
    daemon.publish(tabs(&["tree", "workspace"])).await;

    assert!(daemon.plan().await.is_empty());

    for (id, reason) in [
        ("tree", REASON_WORKTREE_MISSING),
        ("workspace", REASON_WORKSPACE_MISSING),
    ] {
        assert_eq!(
            continuity(&daemon.record(id)),
            (PaneState::NotRunning, PaneContinuityState::Failed, Some(reason))
        );
    }
    assert_eq!(sessions(&daemon.layout()), ["tree", "workspace"]);
}

#[tokio::test]
async fn a_handover_takes_over_queued_restores_and_loses_nothing_else() {
    let host = Host::new();
    let first = host.start();
    first.seed(vec![host.pane("a")]).await;
    first.publish(tabs(&["a"])).await;
    first.plan().await;
    let planned = first.replacement("a");
    let mut queued_record = first.record(&planned);
    queued_record.attempts = 1;
    queued_record.last_attempt_at_ms = Some(queued_record.updated_at_ms);
    first.seed(vec![queued_record, host.pane("elsewhere")]).await;
    drop(first);

    let successor = host.start();
    let queued = successor
        .plan_after(true, PaneRecordsHeader::default())
        .await;

    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].restore.session_id, planned);
    assert_eq!(queued[0].restore.recovered_from, "a");
    assert_eq!(queued[0].restore.attempts, 1);
    assert_eq!(successor.record("elsewhere").state, PaneState::Running);
    assert_eq!(successor.layout().revision, 2);
}

#[tokio::test]
async fn leaves_owned_elsewhere_stay_untouched() {
    let host = Host::new();
    let daemon = host.start();
    let paired = "daemon-session:host:1";
    let mut ssh = SharedPane::leaf("ssh", "ssh-session");
    let mut browser = SharedPane::leaf("browser", "");
    let mut file = SharedPane::leaf("file", "");
    if let SharedPane::Leaf { host_id, .. } = &mut ssh {
        *host_id = Some("host".into());
    }
    for (leaf, kind) in [(&mut browser, "browser"), (&mut file, "file")] {
        if let SharedPane::Leaf { pane_kind, .. } = leaf {
            *pane_kind = Some(kind.into());
        }
    }
    let mut published = tabs(&["unknown"]);
    published[0].pane_tree = Some(split(vec![
        ssh,
        SharedPane::leaf("paired", paired),
        browser,
        file,
        SharedPane::leaf("spawning", ""),
        SharedPane::leaf("unknown", "unknown"),
    ]));
    daemon.publish(published).await;

    assert!(daemon.plan().await.is_empty());

    assert_eq!(daemon.layout().revision, 1);
    let orphan = daemon
        .service
        .recovery
        .orphan_continuity("unknown")
        .expect("the unrecorded terminal leaf");
    assert_eq!(
        (orphan.state, orphan.owned),
        (PaneContinuityState::Interrupted, false)
    );
    for id in ["ssh-session", paired, ""] {
        assert!(daemon.service.recovery.orphan_continuity(id).is_none(), "{id}");
    }
}

#[tokio::test]
async fn a_later_layout_put_naming_a_replaced_id_is_normalized() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    daemon.publish(tabs(&["a"])).await;
    daemon.plan().await;

    let stored = daemon
        .service
        .put_layout("ws", 2, tabs(&["a"]))
        .await
        .unwrap();

    assert_eq!(sessions(&stored), [daemon.replacement("a")]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_queued_restore_spawns_under_its_planned_id_with_the_held_claim() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.args(["-c", "exec sleep 60"]);
    daemon.service.set_test_shell_command(command);
    let queued = daemon.plan().await.remove(0);
    let planned = queued.restore.session_id.clone();

    let spawned = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        daemon.service.spawn_queued_restore(
            queued,
            ferryx_daemon::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
        ),
    )
    .await
    .expect("the spawn does not wait on its own claim")
    .unwrap();

    assert_eq!(spawned, planned);
    let record = daemon.record(&planned);
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(record.recovered_from.as_deref(), Some("a"));
    daemon.service.handle_close(&planned).await.unwrap();
}

/// The real startup order, in a child process with private runtime directories.
#[cfg(unix)]
mod boot {
    use super::*;
    use ferryx_daemon::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const CHILD_ROOT: &str = "FERRYX_PANE_RECOVERY_BOOT_ROOT";
    const BOUND: Duration = Duration::from_secs(60);

    async fn first_layout(socket: &Path) -> SharedLayout {
        let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let mut reply = None;
        for request in [
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: None,
            },
            DaemonRequest::LayoutGet {
                workspace_id: "ws".into(),
                worktree_key: None,
                after_revision: None,
            },
        ] {
            let mut line = serde_json::to_string(&request).unwrap();
            line.push('\n');
            write.write_all(line.as_bytes()).await.unwrap();
            let mut answer = String::new();
            read.read_line(&mut answer).await.unwrap();
            reply = Some(serde_json::from_str::<DaemonResponse>(answer.trim()).unwrap());
        }
        match reply {
            Some(DaemonResponse::LayoutOk { layout }) => layout,
            other => panic!("unexpected answer: {other:?}"),
        }
    }

    async fn child(root: &Path) {
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let server = Arc::new(DaemonServer::new_with_paths(
            Some(root.join("state/config")),
            Some(root.join("state/auth")),
        ));
        server
            .handle_register_workspace("ws", repo.to_str().unwrap())
            .unwrap();
        let daemon = server.session_service.clone();
        let record = pane("lost", &repo);
        daemon
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(record.session_id.clone(), record);
                Ok::<_, Infallible>(())
            })
            .await
            .unwrap()
            .unwrap();
        daemon.put_layout("ws", 0, tabs(&["lost"])).await.unwrap();

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let running = tokio::spawn(
            Arc::clone(&server).run_server_with_handover_and_readiness(None, Some(ready_tx)),
        );
        tokio::time::timeout(BOUND, ready_rx)
            .await
            .expect("ready in time")
            .expect("ready");
        for directory in ["run", "legacy"] {
            let layout = tokio::time::timeout(
                BOUND,
                first_layout(&root.join(directory).join("daemon.sock")),
            )
            .await
            .expect("answered in time");
            let replacement = daemon.pane_continuity.records().records["lost"]
                .replacement_id
                .clone()
                .expect("replaced");
            assert_eq!(layout.revision, 2, "{directory}");
            assert_eq!(sessions(&layout), [replacement], "{directory}");
        }
        running.abort();
    }

    #[test]
    fn the_first_layout_read_on_both_sockets_is_already_recovered() {
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(child(Path::new(&root)));
            return;
        }
        // Short, so the socket paths fit.
        let root = tempfile::Builder::new()
            .prefix("fx-rec-")
            .tempdir_in("/tmp")
            .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "daemon::pane_continuity::recovery::boot::the_first_layout_read_on_both_sockets_is_already_recovered",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD_ROOT, root.path())
            .env("FERRYX_RUNTIME_DIR", root.path().join("run"))
            .env("FERRYX_LEGACY_RUNTIME_DIR", root.path().join("legacy"))
            .env("FERRYX_DATA_DIR", root.path().join("data"))
            .env("HOME", root.path())
            .output()
            .expect("run the child daemon");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
