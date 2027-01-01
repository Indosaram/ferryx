//! The plan a start makes for the panes of an earlier daemon.
use ferryx_daemon::daemon::pane_continuity::generation::{
    read_generation, DaemonStart, Generation, GenerationGap, GenerationStart, PreviousOwner,
    OLDER_VERSION_RAN,
};
use ferryx_daemon::daemon::pane_continuity::records::mark_awaiting_exit;
use ferryx_daemon::daemon::pane_continuity::records::SpawnedPane;
use ferryx_daemon::daemon::pane_continuity::recovery::{
    QueuedRestore, REASON_AGENT_NOT_RESUMABLE, REASON_ATTEMPTS_EXHAUSTED, REASON_ENDED_AT_SHUTDOWN,
    REASON_PROCESS_SURVIVED, REASON_WORKSPACE_MISSING, REASON_WORKTREE_MISSING,
};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneKind, PaneProcess, PaneRecord, PaneRecordsHeader, PaneState,
    PANE_LAYOUTS_FILE_NAME, PANE_RECORDS_FILE_NAME,
};
use ferryx_daemon::daemon::protocol::{
    AgentProviderSession, AgentProviderSessionKey, DaemonResponse, PaneContinuityState,
    TerminalStartup,
};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::{
    DaemonSessionService, LayoutPutError, SpawnRequestFingerprint, StoredSessionMeta,
};
use ferryx_daemon::remote::machine_protocol::{
    Completeness, SharedLayout, SharedPane, SharedPaneDirection, SharedTab, SharedTabContent,
};
use ferryx_foundation::scoped_contracts::Epoch;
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
        let daemon = self.start_registered();
        daemon.register(self);
        daemon
    }

    /// A daemon that only knows the workspaces an earlier one saved.
    fn start_registered(&self) -> Daemon {
        let server = DaemonServer::new_with_paths(
            Some(self.root.path().join("config")),
            Some(self.root.path().join("auth")),
        );
        // A process that survives is judged at once; a test that waits for an exit extends this.
        *server.session_service.recovery.dying_bound.lock() = Some(std::time::Duration::ZERO);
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
        shell: None,
        startup: None,
        pid: None,
        restore: None,
    }
    .into_record()
}

/// What a daemon left that wrote `previous` and nothing that tells when it was last alive.
pub(super) fn left(previous: PaneRecordsHeader) -> Generation {
    Generation {
        gap: GenerationGap::None,
        previous,
        last_alive_ms: None,
    }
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
        custom_label: None,
        unpinned: false,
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
    fn register(&self, host: &Host) {
        self._server
            .handle_register_workspace("ws", host.repo.path().to_str().unwrap())
            .unwrap();
    }

    /// Waits for a dying process longer than any test runs.
    fn wait_for_exits(&self) {
        *self.service.recovery.dying_bound.lock() = Some(std::time::Duration::from_secs(3600));
    }

    async fn settle(&self) -> Vec<QueuedRestore> {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.service.settle_pending_restores(),
        )
        .await
        .expect("settled in time");
        std::iter::from_fn(|| self.service.recovery.take_next()).collect()
    }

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
            .plan_pane_recovery(handover, Some(left(previous)))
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
    let ids: Vec<_> = queued
        .iter()
        .map(|q| q.restore.session_id.clone())
        .collect();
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
        custom_label: None,
        unpinned: false,
        pane_tree: None,
    };
    let mut published = tabs(&["a"]);
    published.push(file.clone());
    daemon.publish(published).await;

    daemon.plan().await;

    assert_eq!(daemon.layout().revision, 2);
    assert_eq!(daemon.layout().tabs.get(1), Some(&file));
}

#[cfg(unix)]
#[tokio::test]
async fn a_leftover_shell_does_not_keep_a_lost_agent_pane_from_resuming() {
    let host = Host::new();
    let daemon = host.start();
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", "echo ready; read _"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // macOS's /bin/sh execs the real shell first, and has no readable command meanwhile.
    let mut ready = String::new();
    let mut output = std::io::BufReader::new(shell.stdout.take().unwrap());
    std::io::BufRead::read_line(&mut output, &mut ready).unwrap();
    assert_eq!(ready, "ready\n");
    let leftover = vec![PaneProcess {
        pid: shell.id(),
        start_time: ferryx_foundation::util::process_start_time(shell.id()),
    }];
    let mut agent = host.pane("agent");
    agent.kind = PaneKind::Agent;
    agent.agent_type = Some("claude".into());
    agent.provider_session = Some(conversation("conversation-1"));
    agent.processes = leftover.clone();
    // A shell pane keeps the rule that any living process keeps it from coming back.
    let mut plain = host.pane("shell");
    plain.processes = leftover;
    daemon.seed(vec![agent, plain]).await;

    let queued = daemon.plan().await;
    // The plain shell first gets time to end.
    assert!(daemon.settle().await.is_empty());

    assert_eq!(queued.len(), 1);
    assert!(matches!(
        &queued[0].startup,
        Some(TerminalStartup::AgentResume { .. })
    ));
    assert_eq!(
        continuity(&daemon.record("shell")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_PROCESS_SURVIVED)
        )
    );
    shell.kill().unwrap();
    shell.wait().unwrap();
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
    // Whatever else is known of a pane, without a conversation no Retry can bring it back.
    let mut older = unproven.clone();
    older.session_id = "older".into();
    older.continuity = PaneContinuity {
        state: PaneContinuityState::Interrupted,
        reason: Some(OLDER_VERSION_RAN.into()),
    };
    let mut ended = unproven.clone();
    ended.session_id = "ended".into();
    ended.kind = PaneKind::Shell;
    ended.agent_ended_at_ms = Some(100_000);
    let mut exited = unproven.clone();
    exited.session_id = "exited".into();
    exited.state = PaneState::Exited;
    exited.updated_at_ms = 100_000;
    let mut surviving = older.clone();
    surviving.session_id = "surviving".into();
    surviving.processes = vec![PaneProcess {
        pid: std::process::id(),
        start_time: ferryx_foundation::util::process_start_time(std::process::id()),
    }];
    daemon
        .seed(vec![agent, unproven, older, ended, exited, surviving])
        .await;

    let previous = PaneRecordsHeader {
        stopping_at_ms: Some(101_000),
        ..Default::default()
    };
    let queued = daemon.plan_after(false, previous).await;
    // The surviving process first gets time to end.
    assert!(daemon.settle().await.is_empty());

    assert_eq!(queued.len(), 1);
    assert!(matches!(
        &queued[0].startup,
        Some(TerminalStartup::AgentResume { provider_session, .. })
            if provider_session.id == "conversation-1"
    ));
    for (pane, reason) in [
        ("unproven", REASON_AGENT_NOT_RESUMABLE),
        ("older", REASON_AGENT_NOT_RESUMABLE),
        ("ended", REASON_AGENT_NOT_RESUMABLE),
        ("exited", REASON_AGENT_NOT_RESUMABLE),
        ("surviving", REASON_PROCESS_SURVIVED),
    ] {
        assert_eq!(
            continuity(&daemon.record(pane)),
            (
                PaneState::NotRunning,
                PaneContinuityState::Interrupted,
                Some(reason)
            ),
            "{pane}"
        );
    }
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
async fn a_pane_that_was_awaiting_an_exit_is_judged_like_a_running_one() {
    let host = Host::new();
    let daemon = host.start();
    let own = PaneProcess {
        pid: std::process::id(),
        start_time: ferryx_foundation::util::process_start_time(std::process::id()),
    };
    let mut records = Vec::new();
    for alive in [true, false] {
        for marked in [true, false] {
            let mut record = host.pane(&format!("{alive}-{marked}"));
            if alive {
                record.processes = vec![own.clone()];
            }
            if marked {
                mark_awaiting_exit(&mut record);
            }
            records.push(record);
        }
    }
    daemon.seed(records).await;

    daemon.plan().await;
    daemon.settle().await;

    for alive in [true, false] {
        let marked = daemon.record(&format!("{alive}-true"));
        let running = daemon.record(&format!("{alive}-false"));
        assert_eq!(continuity(&marked), continuity(&running), "alive {alive}");
        assert_eq!(marked.attempts, running.attempts, "alive {alive}");
        assert_eq!(
            marked.replacement_id.is_some(),
            running.replacement_id.is_some(),
            "alive {alive}"
        );
    }
}

#[tokio::test]
async fn a_successor_interrupts_a_waiting_pane_whose_process_survived() {
    let host = Host::new();
    let daemon = host.start();
    let mut waiting = host.pane("waiting");
    waiting.processes = vec![PaneProcess {
        pid: std::process::id(),
        start_time: ferryx_foundation::util::process_start_time(std::process::id()),
    }];
    mark_awaiting_exit(&mut waiting);
    daemon.seed(vec![waiting]).await;

    daemon.plan_after(true, PaneRecordsHeader::default()).await;
    daemon.settle().await;

    assert_eq!(
        continuity(&daemon.record("waiting")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_PROCESS_SURVIVED)
        )
    );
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
    // The process first gets time to end.
    assert!(daemon.settle().await.is_empty());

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
    assert!(daemon.settle().await.is_empty());

    let parked = [daemon.replacement("tree"), daemon.replacement("workspace")];
    for (id, reason) in parked
        .iter()
        .zip([REASON_WORKTREE_MISSING, REASON_WORKSPACE_MISSING])
    {
        assert_eq!(
            continuity(&daemon.record(id)),
            (
                PaneState::NotRunning,
                PaneContinuityState::Failed,
                Some(reason)
            )
        );
    }
    assert_eq!(sessions(&daemon.layout()), parked);
}

/// A first daemon's two panes, then the repository goes away as an unmounted volume would.
async fn unmounted() -> (Host, std::path::PathBuf) {
    let host = Host::new();
    let first = host.start();
    let mut sleeping = host.pane("sleeping");
    sleeping.state = PaneState::Hibernated;
    first.seed(vec![host.pane("a"), sleeping]).await;
    first.publish(tabs(&["a", "sleeping"])).await;
    drop(first);
    let away = host.repo.path().with_extension("away");
    std::fs::rename(host.repo.path(), &away).unwrap();
    (host, away)
}

#[tokio::test]
async fn a_workspace_that_appears_after_the_plan_is_restored() {
    let (host, away) = unmounted().await;
    let daemon = host.start_registered();

    assert!(daemon.plan().await.is_empty());
    let planned = daemon.replacement("a");
    assert_eq!(daemon.record(&planned).state, PaneState::Restoring);
    assert_eq!(sessions(&daemon.layout()), [planned.as_str(), "sleeping"]);
    std::fs::rename(&away, host.repo.path()).unwrap();

    let queued = daemon.settle().await;

    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].restore.session_id, planned);
    assert_eq!(
        continuity(&daemon.record("sleeping")).1,
        PaneContinuityState::None
    );
}

#[tokio::test]
async fn a_missing_workspace_is_judged_while_an_agent_waits_for_a_listing() {
    let (host, _away) = unmounted().await;
    let daemon = host.start_registered();
    let mut agent = host.pane("waiting");
    agent.kind = PaneKind::Agent;
    agent.agent_type = Some("claude".into());
    agent.provider_session = Some(conversation("waiting"));
    agent.processes = vec![PaneProcess {
        pid: i32::MAX as u32,
        start_time: Some(1),
    }];
    let failures = &daemon.service.recovery.listing_failures;
    failures.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    judged_beside(&daemon, agent).await;
}

#[tokio::test]
async fn a_missing_workspace_is_judged_while_a_pane_waits_for_an_exit() {
    let (host, _away) = unmounted().await;
    let daemon = host.start_registered();
    let mut shell = host.pane("waiting");
    shell.processes = vec![PaneProcess {
        pid: std::process::id(),
        start_time: ferryx_foundation::util::process_start_time(std::process::id()),
    }];
    daemon.wait_for_exits();
    judged_beside(&daemon, shell).await;
}

/// The pane whose workspace is away is judged while `waiting` still is not.
async fn judged_beside(daemon: &Daemon, waiting: PaneRecord) {
    daemon.seed(vec![waiting]).await;
    assert!(daemon.plan().await.is_empty());
    let planned = daemon.replacement("a");

    let mut changed = daemon.service.pane_records.subscribe();
    let settling = daemon.service.settle_pending_restores();
    tokio::pin!(settling);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while daemon.record(&planned).state == PaneState::Restoring {
            tokio::select! {
                () = &mut settling => panic!("settled before the waiting pane was judged"),
                change = changed.changed() => change.unwrap(),
            }
        }
    })
    .await
    .expect("judged in time");

    assert_eq!(
        continuity(&daemon.record(&planned)).2,
        Some(REASON_WORKSPACE_MISSING)
    );
    assert_eq!(daemon.record("waiting").state, PaneState::Running);
}

#[tokio::test]
async fn a_close_from_another_machine_cancels_a_restore_and_no_process_starts() {
    let (host, away) = unmounted().await;
    let daemon = host.start_registered();
    daemon.plan().await;
    std::fs::rename(&away, host.repo.path()).unwrap();
    let queued = daemon.settle().await.remove(0);
    let planned = queued.restore.clone();

    let bound = std::time::Duration::from_secs(30);
    let closed =
        daemon
            .service
            .close_machine(ferryx_daemon::daemon::session_service::MachineClose {
                device: "phone",
                request: "close-restoring",
                digest: "close",
                id: &planned.session_id,
                expected_epoch: ferryx_foundation::scoped_contracts::Epoch(daemon.service.epoch),
                remove_panes: false,
                check: Arc::new(|| Ok(())),
            });
    tokio::time::timeout(bound, closed)
        .await
        .expect("the close of a queued restore returned")
        .unwrap();
    // The way the drain starts it: the restore takes over the claim the plan holds.
    let spawned = daemon.service.spawn_queued_restore(
        queued,
        ferryx_daemon::daemon::session_service::SpawnOptions {
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
        },
    );
    let spawned = tokio::time::timeout(bound, spawned)
        .await
        .expect("the spawn of the cancelled restore returned");

    assert!(spawned.is_err(), "{spawned:?}");
    assert!(daemon.service.terminal_service.list_sessions().is_empty());
    assert_eq!(daemon.record(&planned.session_id).state, PaneState::Closed);
    assert_eq!(daemon.service.spawn_claims.in_flight(), 0);
}

#[tokio::test]
async fn a_workspace_still_missing_parks_the_pane_until_a_later_start_finds_it() {
    let (host, away) = unmounted().await;
    let absent = host.start_registered();
    absent.plan().await;
    assert!(absent.settle().await.is_empty());
    let planned = absent.replacement("a");
    let parked = (
        PaneState::NotRunning,
        PaneContinuityState::Failed,
        Some(REASON_WORKSPACE_MISSING),
    );
    assert_eq!(continuity(&absent.record(&planned)), parked);
    assert_eq!(
        continuity(&absent.record("sleeping")),
        (
            PaneState::Hibernated,
            PaneContinuityState::Failed,
            Some(REASON_WORKSPACE_MISSING)
        )
    );
    absent
        .service
        .retry_pane_restore(&planned)
        .await
        .expect_err("nothing to open yet");
    assert_eq!(continuity(&absent.record(&planned)), parked);
    drop(absent);
    std::fs::rename(&away, host.repo.path()).unwrap();

    let back = host.start();
    let queued = back.plan().await;

    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].restore.session_id, planned,
        "no process ever had it"
    );
    assert_eq!(
        continuity(&back.record("sleeping")),
        (PaneState::Hibernated, PaneContinuityState::None, None)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_restore_drain_spawns_a_pane_the_plan_held_back() {
    let (host, away) = unmounted().await;
    let daemon = host.start_registered();
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.args(["-c", "exec sleep 60"]);
    daemon.service.set_test_shell_command(command);
    daemon.service.plan_pane_recovery(false, None).await;
    let planned = daemon.replacement("a");
    std::fs::rename(&away, host.repo.path()).unwrap();
    daemon.register(&host);

    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        Arc::clone(&daemon.service).run_pane_restores(),
    )
    .await
    .expect("the drain ends");

    assert_eq!(daemon.record(&planned).state, PaneState::Running);
    daemon.service.handle_close(&planned).await.unwrap();
}

/// The limit agents and shells share, on every platform; `resume.rs` proves it with agents.
#[tokio::test]
async fn a_fourth_restore_waits_until_one_of_three_ends() {
    const BOUND: std::time::Duration = std::time::Duration::from_secs(60);
    let host = Host::new();
    let daemon = host.start();
    daemon
        .seed(["a", "b", "c", "d", "e"].map(|id| host.pane(id)).to_vec())
        .await;
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    *daemon.service.local_spawn_hook.lock() = Some(Arc::new(move |_: &str| {
        // One message ends one restore; dropping the sender ends all.
        let _ = held.lock().unwrap().recv();
        Err("no pty".to_string())
    }));
    daemon
        .service
        .plan_pane_recovery(false, Some(left(PaneRecordsHeader::default())))
        .await;
    let recovery = &daemon.service.recovery;
    assert_eq!(recovery.queue_len(), 5);
    let count = |wanted: &dyn Fn(&PaneRecord) -> bool| {
        let records = daemon.service.pane_continuity.records();
        records
            .records
            .values()
            .filter(|record| record.replacement_id.is_none() && wanted(record))
            .count()
    };

    let mut changed = daemon.service.pane_records.subscribe();
    let restoring = tokio::spawn(Arc::clone(&daemon.service).run_pane_restores());
    tokio::time::timeout(BOUND, async {
        while count(&|record| record.attempts == 1) < 3 {
            changed.changed().await.unwrap();
        }
        assert_eq!(recovery.queue_len(), 2);
        release.send(()).unwrap();
        while recovery.queue_len() == 2 {
            changed.changed().await.unwrap();
        }
        assert_eq!(recovery.queue_len(), 1);
        assert_eq!(count(&|record| record.state == PaneState::NotRunning), 1);
        drop(release);
        restoring.await.unwrap();
    })
    .await
    .expect("every restore had its turn");

    assert_eq!(recovery.queue_len(), 0);
    assert_eq!(count(&|record| record.state == PaneState::NotRunning), 5);
}

/// A crash after the catalog dropped the project and before its panes were closed.
#[tokio::test]
async fn a_removed_project_added_again_does_not_get_its_panes_back() {
    let host = Host::new();
    {
        let daemon = host.start();
        let mut parked = host.pane("parked");
        parked.state = PaneState::NotRunning;
        let mut exited = host.pane("exited");
        exited.state = PaneState::Exited;
        exited.exit_code = Some(143);
        // Its project is unknown too, but nobody removed it.
        let mut other = host.pane("other");
        other.workspace_id = "unlisted".into();
        daemon
            .seed(vec![host.pane("a"), parked, exited, other])
            .await;
        daemon.publish(tabs(&["a", "parked"])).await;
        daemon.service.record_removal("ws").await.unwrap();
        daemon.service.workspace_service.unregister("ws").unwrap();
    }

    let restarted = host.start_registered();
    assert!(restarted.plan().await.is_empty());
    let pending = restarted.service.finish_recorded_removals().await;
    assert!(pending.is_empty());
    for id in ["a", "parked", "exited"] {
        assert_eq!(restarted.record(id).state, PaneState::Closed, "{id}");
    }
    assert_ne!(restarted.record("other").state, PaneState::Closed);
    let layouts = restarted.service.pane_continuity.layouts();
    assert!(layouts.removals.is_empty());

    restarted.register(&host);
    let next = host.start_registered();
    assert!(next.plan().await.is_empty());
    assert!(next.settle().await.is_empty());
    assert_eq!(next.record("a").state, PaneState::Closed);
}

/// An older daemon that still runs `pane` and answers nothing by itself.
#[cfg(unix)]
fn add_older_daemon(
    daemon: &Daemon,
    pane: &str,
) -> (tempfile::TempDir, std::os::unix::net::UnixListener) {
    let sockets = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(
        sockets.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let socket = sockets.path().join("older.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    daemon._server.session_router.add_legacy_peer(Arc::new(
        ferryx_daemon::daemon::proxy::LegacyPeer::new(socket, vec![pane.into()]),
    ));
    (sockets, listener)
}

/// The desktop's requests share one connection, so its project list must not wait for a close.
#[cfg(unix)]
#[tokio::test]
async fn a_project_sync_does_not_wait_for_a_removal_and_is_asked_for_again_after_it() {
    use ferryx_daemon::daemon::protocol::{DaemonRequest, DAEMON_PROTOCOL_VERSION};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    const BOUND: std::time::Duration = std::time::Duration::from_secs(30);

    let host = Host::new();
    {
        let daemon = host.start();
        daemon.seed(vec![host.pane("older")]).await;
        daemon.service.record_removal("ws").await.unwrap();
        daemon.service.workspace_service.unregister("ws").unwrap();
    }
    let daemon = host.start_registered();
    let (_sockets, listener) = add_older_daemon(&daemon, "older");
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    assert!(daemon.plan().await.is_empty());
    let mut events = daemon.service.remote_event_tx.subscribe();
    let sync = || {
        daemon.service.sync_desktop_local_projects(vec![
            ferryx_daemon::remote::workspace_catalog::DesktopLocalProject {
                workspace_id: "ws".into(),
                repo_root: host.repo.path().to_path_buf(),
            },
        ])
    };
    let members = || {
        let catalog = daemon.service.workspace_service.catalog().unwrap();
        catalog.desktop_local_projects.unwrap_or_default().len()
    };

    sync().await.unwrap();
    // The sync started the close, which is still waiting for its first answer.
    let (stream, _) = tokio::time::timeout(BOUND, listener.accept())
        .await
        .expect("the older daemon is asked")
        .unwrap();
    sync().await.unwrap();
    assert_eq!(members(), 0);
    let layouts = daemon.service.pane_continuity.layouts();
    assert!(layouts.removals.contains("ws"));
    assert!(events.try_recv().is_err());

    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    for _ in 0..2 {
        let line = tokio::time::timeout(BOUND, lines.next_line())
            .await
            .expect("the older daemon is asked")
            .unwrap()
            .expect("the close still waits for its answer");
        let answer = match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
            DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                pid: 1,
                epoch: 1,
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: None,
                capabilities: Vec::new(),
                admission_time_unix_ms: None,
            },
            DaemonRequest::Close { .. } => DaemonResponse::CloseOk,
            other => panic!("unexpected request: {other:?}"),
        };
        let mut json = serde_json::to_string(&answer).unwrap();
        json.push('\n');
        writer.write_all(json.as_bytes()).await.unwrap();
    }

    let event = tokio::time::timeout(BOUND, events.recv())
        .await
        .expect("the desktop is told")
        .unwrap();
    assert_eq!(event.event, "desktop_local_projects_resync");
    assert_eq!(daemon.record("older").state, PaneState::Closed);
    // A window that has not heard of the removal still lists it. Somebody has to add it again.
    sync().await.unwrap();
    assert_eq!(members(), 0);
    let folder = host.repo.path().to_str().unwrap();
    daemon
        ._server
        .handle_register_workspace("ws", folder)
        .unwrap();
    sync().await.unwrap();
    assert_eq!(members(), 1);
}

/// A pane that an older daemon still runs, and one whose process outlived its daemon: the start
/// only writes, and what it could not end is ended by a later one.
#[cfg(unix)]
#[tokio::test]
async fn a_start_does_not_wait_for_the_closes_of_a_removed_project() {
    let host = Host::new();
    let (surviving, mut child) = waiting_shell(&host);
    let survivor = surviving.session_id.clone();
    {
        let daemon = host.start();
        daemon.seed(vec![host.pane("older"), surviving]).await;
        daemon.service.record_removal("ws").await.unwrap();
        daemon.service.workspace_service.unregister("ws").unwrap();
    }

    let restarted = host.start_registered();
    let (_sockets, listener) = add_older_daemon(&restarted, "older");
    assert!(restarted.plan().await.is_empty());
    // Nobody was asked to close anything, and nothing was ended.
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(restarted.record(&survivor).state, PaneState::NotRunning);

    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let finishing = restarted.service.finish_recorded_removals();
    let hang_up = async {
        let connection =
            tokio::time::timeout(std::time::Duration::from_secs(30), listener.accept())
                .await
                .expect("the older daemon is asked")
                .unwrap();
        // Refuses any further attempt before this one ends.
        drop(listener);
        drop(connection);
    };
    let (pending, ()) = tokio::join!(finishing, hang_up);
    assert!(pending.contains("ws"));
    child.wait().unwrap();
    assert_eq!(restarted.record(&survivor).state, PaneState::Closed);
    let layouts = restarted.service.pane_continuity.layouts();
    assert!(layouts.removals.contains("ws"));

    let next = host.start_registered();
    assert!(next.plan().await.is_empty());
    assert!(next.service.finish_recorded_removals().await.is_empty());
    assert_eq!(next.record("older").state, PaneState::Closed);
    assert!(next.service.pane_continuity.layouts().removals.is_empty());
}

#[tokio::test]
async fn a_failed_records_or_layout_write_is_made_again_in_the_same_run() {
    for file in [PANE_RECORDS_FILE_NAME, PANE_LAYOUTS_FILE_NAME] {
        let host = Host::new();
        let daemon = host.start();
        daemon.seed(vec![host.pane("a")]).await;
        daemon.publish(tabs(&["a"])).await;
        // A file cannot be renamed over a directory.
        let path = host.root.path().join(file);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        let early = daemon.plan().await;
        assert_eq!(daemon.layout().revision, 1, "{file}");
        std::fs::remove_dir(&path).unwrap();
        let late = daemon.settle().await;

        assert_eq!(early.len() + late.len(), 1, "{file}");
        assert_eq!(daemon.layout().revision, 2, "{file}");
        assert_eq!(
            sessions(&daemon.layout()),
            [daemon.replacement("a")],
            "{file}"
        );
    }
}

#[tokio::test]
async fn nothing_is_planned_until_the_generation_is_opened() {
    for older_ran in [false, true] {
        let host = Host::new();
        let daemon = host.start();
        daemon.seed(vec![host.pane("a")]).await;
        let Ok(()) = daemon
            .service
            .pane_continuity
            .update_records_blocking(|file| {
                file.header.daemon_epoch = 1;
                Ok::<_, Infallible>(())
            })
            .unwrap();
        let start = GenerationStart {
            epoch: daemon.service.epoch,
            start: DaemonStart::Cold,
            crash_log: None,
            remote_sessions: host.root.path().join("remote_sessions.json"),
            previous_owner: older_ran.then_some(PreviousOwner {
                epoch: 2,
                modified_ms: u64::MAX,
            }),
            held: Default::default(),
            predecessor_pids: Vec::new(),
        };
        let pending = Arc::new(read_generation(&daemon.service.pane_continuity, start));
        // A file cannot be renamed over a directory.
        let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        assert!(daemon
            .service
            .open_pane_generation_or_defer(pending)
            .await
            .is_none());
        assert!(daemon.plan().await.is_empty());
        assert_eq!(daemon.record("a").state, PaneState::Running);
        assert!(daemon.service.retry_pane_restore("a").await.is_err());

        std::fs::remove_dir(&path).unwrap();
        let queued = daemon.settle().await;

        let header = daemon.service.pane_continuity.records().header.clone();
        assert_eq!(header.daemon_epoch, daemon.service.epoch);
        if older_ran {
            assert!(queued.is_empty());
            assert_eq!(
                continuity(&daemon.record("a")),
                (
                    PaneState::NotRunning,
                    PaneContinuityState::Interrupted,
                    Some(OLDER_VERSION_RAN)
                )
            );
        } else {
            assert_eq!(queued.len(), 1);
        }
    }
}

/// The start of a daemon that finds a header of epoch 1, with its open refused by the disk.
async fn deferred_older_generation(host: &Host, daemon: &Daemon) {
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records_blocking(|file| {
            file.header.daemon_epoch = 1;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    let start = GenerationStart {
        epoch: daemon.service.epoch,
        start: DaemonStart::Cold,
        crash_log: None,
        remote_sessions: host.root.path().join("remote_sessions.json"),
        previous_owner: Some(PreviousOwner {
            epoch: 2,
            modified_ms: u64::MAX,
        }),
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let pending = Arc::new(read_generation(&daemon.service.pane_continuity, start));
    let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(daemon
        .service
        .open_pane_generation_or_defer(pending)
        .await
        .is_none());
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, saved).unwrap();
}

#[tokio::test]
async fn a_write_before_the_stamp_keeps_the_gap_for_the_next_start() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    deferred_older_generation(&host, &daemon).await;

    // The daemon dies after this write, before its settling loop ran.
    daemon.service.pane_records.mark_stopping().await;
    drop(daemon);
    let next = host.start_registered();

    assert!(next.plan().await.is_empty());
    assert_eq!(
        continuity(&next.record("a")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(OLDER_VERSION_RAN)
        )
    );
}

#[tokio::test]
async fn a_late_stamp_leaves_a_pane_recorded_since_the_read() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    let start = GenerationStart {
        epoch: daemon.service.epoch,
        start: DaemonStart::Cold,
        crash_log: None,
        remote_sessions: host.root.path().join("remote_sessions.json"),
        previous_owner: Some(PreviousOwner {
            epoch: daemon.service.epoch + 1,
            modified_ms: u64::MAX,
        }),
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records_blocking(|file| {
            file.header.daemon_epoch = 1;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    let pending = Arc::new(read_generation(&daemon.service.pane_continuity, start));
    daemon.seed(vec![host.pane("late")]).await;

    assert!(daemon
        .service
        .open_pane_generation_or_defer(pending)
        .await
        .is_some());

    assert_eq!(
        continuity(&daemon.record("late")),
        (PaneState::Running, PaneContinuityState::None, None)
    );
    assert_eq!(
        daemon.record("a").continuity.reason.as_deref(),
        Some(OLDER_VERSION_RAN)
    );
}

#[tokio::test]
async fn stopping_leaves_records_another_daemon_stamped_as_they_are() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    let other = daemon.service.epoch + 1;
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records_blocking(|file| {
            file.header.daemon_epoch = other;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
    let before = std::fs::read(&path).unwrap();

    daemon._server.shutdown_gracefully("test").await;

    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn a_closed_pane_stays_closed_when_it_points_at_a_live_one() {
    let host = Host::new();
    let daemon = host.start();
    let mut closed = host.pane("a");
    closed.state = PaneState::Closed;
    closed.replacement_id = Some("live".into());
    daemon.seed(vec![closed, host.pane("live")]).await;

    let ended = daemon.service.ended_pane("a").expect("a recorded end");
    assert_eq!((ended.end, ended.may_return), ("closed", false));
}

#[tokio::test]
async fn a_pane_stays_restoring_while_its_plan_is_not_written() {
    let host = Host::new();
    let daemon = host.start();
    let mut older = host.pane("older");
    older.state = PaneState::NotRunning;
    older.continuity = PaneContinuity {
        state: PaneContinuityState::Interrupted,
        reason: Some(OLDER_VERSION_RAN.into()),
    };
    daemon
        .seed(vec![host.pane("a"), older, host.pane("unsaved")])
        .await;
    // A file cannot be renamed over a directory.
    let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    assert!(daemon.plan().await.is_empty());
    daemon.service.session_metadata.write().insert(
        "unsaved".into(),
        StoredSessionMeta {
            lineage: None,
            spawned_agent: None,
            continuity_not_saved: true,
            client_request_id: "unsaved-request".into(),
            machine_session: None,
            workspace_id: "ws".into(),
            worktree: None,
            cwd: "/work".into(),
            provider_claim: None,
            spawn_fingerprint: SpawnRequestFingerprint {
                workspace_id: "ws".into(),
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
    for (id, state, reason) in [
        ("older", PaneContinuityState::Interrupted, OLDER_VERSION_RAN),
        ("unsaved", PaneContinuityState::Restoring, "notSaved"),
    ] {
        let row = daemon.service.processless_details_for_test(id);
        assert!(
            matches!(
                &row,
                Some(DaemonResponse::DescribeSessionOk { session, .. })
                    if session.continuity.as_ref().is_some_and(|continuity| {
                        continuity.state == state && continuity.reason.as_deref() == Some(reason)
                    })
            ),
            "{id}: {row:?}"
        );
    }

    let row = daemon.service.processless_details_for_test("a");
    assert!(matches!(
        row,
        Some(DaemonResponse::DescribeSessionOk { session, .. })
            if session.continuity.as_ref().is_some_and(|continuity| {
                continuity.state == PaneContinuityState::Restoring
            })
    ));
    let list = daemon
        .service
        .machine_sessions_routed(Epoch(1))
        .await
        .unwrap();
    assert_eq!(list.completeness, Completeness::Partial);
}

#[cfg(unix)]
#[tokio::test]
async fn a_late_plan_tells_clients_to_read_the_panes_it_parked() {
    let host = Host::new();
    let daemon = host.start();
    let mut survivor = host.pane("a");
    survivor.processes = vec![PaneProcess {
        pid: std::process::id(),
        start_time: ferryx_foundation::util::process_start_time(std::process::id()),
    }];
    daemon.seed(vec![survivor]).await;
    let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(daemon.plan().await.is_empty());
    let mut events = daemon.service.workspace_service.machine_events.subscribe();
    let mut desktop = daemon.service.remote_event_tx.subscribe();

    std::fs::remove_dir(&path).unwrap();
    daemon.settle().await;

    assert_eq!(daemon.record("a").state, PaneState::NotRunning);
    assert!(std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| event["type"] == "inventoryInvalidated" && event["sessionId"] == "a"));
    assert!(std::iter::from_fn(|| desktop.try_recv().ok())
        .any(|event| event.event == "local_panes_changed" && event.payload["sessionId"] == "a"));
}

#[tokio::test]
async fn a_layout_clear_that_fails_after_the_stamp_is_finished_before_puts_are_accepted() {
    let host = Host::new();
    let daemon = host.start();
    daemon.publish(tabs(&["old"])).await;
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records_blocking(|file| {
            file.header.daemon_epoch = 1;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    let start = GenerationStart {
        epoch: daemon.service.epoch,
        start: DaemonStart::Handover {
            predecessor_epoch: 2,
        },
        crash_log: None,
        remote_sessions: host.root.path().join("remote_sessions.json"),
        previous_owner: None,
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let pending = Arc::new(read_generation(&daemon.service.pane_continuity, start));
    let path = host.root.path().join(PANE_LAYOUTS_FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(daemon
        .service
        .open_pane_generation_or_defer(pending)
        .await
        .is_none());

    let base = daemon.layout().revision;
    assert!(matches!(
        daemon
            .service
            .put_layout_for("ws", None, base, tabs(&["new"]))
            .await,
        Err(LayoutPutError::Unavailable)
    ));

    std::fs::remove_dir(&path).unwrap();
    daemon.settle().await;
    daemon
        .service
        .put_layout_for("ws", None, 0, tabs(&["new"]))
        .await
        .expect("puts are accepted once the clear is done");
    drop(daemon);

    let next = host.start_registered();
    let start = GenerationStart {
        epoch: next.service.epoch,
        start: DaemonStart::Cold,
        crash_log: None,
        remote_sessions: host.root.path().join("remote_sessions.json"),
        previous_owner: None,
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let pending = Arc::new(read_generation(&next.service.pane_continuity, start));
    assert!(next
        .service
        .open_pane_generation_or_defer(pending)
        .await
        .is_some());
    assert_eq!(sessions(&next.layout()), ["new"]);
}

#[tokio::test]
async fn a_layout_put_waits_for_the_generation_and_survives_the_open() {
    let host = Host::new();
    let daemon = host.start();
    daemon.publish(tabs(&["old"])).await;
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records_blocking(|file| {
            file.header.daemon_epoch = 1;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    // An older version handed over, so the open empties the saved layouts.
    let start = GenerationStart {
        epoch: daemon.service.epoch,
        start: DaemonStart::Handover {
            predecessor_epoch: 2,
        },
        crash_log: None,
        remote_sessions: host.root.path().join("remote_sessions.json"),
        previous_owner: None,
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let pending = Arc::new(read_generation(&daemon.service.pane_continuity, start));
    let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(daemon
        .service
        .open_pane_generation_or_defer(pending)
        .await
        .is_none());

    let base = daemon.layout().revision;
    assert!(matches!(
        daemon
            .service
            .put_layout_for("ws", None, base, tabs(&["new"]))
            .await,
        Err(LayoutPutError::Unavailable)
    ));
    assert_eq!(sessions(&daemon.layout()), ["old"]);

    std::fs::remove_dir(&path).unwrap();
    daemon.settle().await;
    assert_eq!(daemon.layout().revision, 0);
    daemon
        .service
        .put_layout_for("ws", None, 0, tabs(&["new"]))
        .await
        .expect("a first document applies after the open");

    assert_eq!(sessions(&daemon.layout()), ["new"]);
}

#[cfg(unix)]
#[tokio::test]
async fn an_aborted_handover_finishes_the_plan_it_interrupted() {
    let bound = std::time::Duration::from_secs(30);
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    daemon.publish(tabs(&["a"])).await;
    let manager = &daemon._server.handover_manager;
    manager.force_prepared_for_test(host.root.path().join("legacy.sock"));
    daemon.service.pane_continuity.set_writes_closed(true);
    assert!(daemon.plan().await.is_empty());

    let settling = daemon.service.settle_pending_restores();
    tokio::pin!(settling);
    tokio::time::timeout(bound, async {
        tokio::select! {
            () = &mut settling => panic!("settling gave up during the handover"),
            () = daemon.service.recovery.awaiting_reopen.notified() => {}
        }
    })
    .await
    .expect("waiting for the abort in time");
    manager.abort_handover().unwrap();
    tokio::time::timeout(bound, settling)
        .await
        .expect("settled once the handover was aborted");

    let queued = daemon.service.recovery.take_next().expect("planned");
    assert_eq!(queued.restore.session_id, daemon.replacement("a"));
    assert_eq!(daemon.layout().revision, 2);
}

#[tokio::test]
async fn an_agent_that_ended_at_shutdown_is_interrupted_and_not_resumed() {
    let host = Host::new();
    let daemon = host.start();
    let mut ended = host.pane("ended");
    ended.agent_type = Some("claude".into());
    ended.provider_session = Some(conversation("conversation-1"));
    ended.agent_ended_at_ms = Some(100_000);
    daemon.seed(vec![ended]).await;

    let previous = PaneRecordsHeader {
        stopping_at_ms: Some(101_000),
        ..Default::default()
    };
    assert!(daemon.plan_after(false, previous).await.is_empty());

    let record = daemon.record("ended");
    assert_eq!(record.kind, PaneKind::Agent);
    assert_eq!(
        continuity(&record),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_ENDED_AT_SHUTDOWN)
        )
    );
}

#[tokio::test]
async fn a_signal_exit_just_before_a_reboot_is_interrupted() {
    let boot = ferryx_foundation::host_boot::host_boot_time_ms().expect("boot time");
    let host = Host::new();
    let daemon = host.start();
    let mut signalled = host.pane("signalled");
    signalled.state = PaneState::Exited;
    signalled.updated_at_ms = boot - 5_000;
    daemon.seed(vec![signalled]).await;

    // The previous daemon ran under an earlier boot and never wrote a shutdown marker.
    let previous = PaneRecordsHeader {
        host_boot_time_ms: Some(boot - 3_600_000),
        ..Default::default()
    };
    daemon.plan_after(false, previous).await;

    assert_eq!(
        continuity(&daemon.record("signalled")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_ENDED_AT_SHUTDOWN)
        )
    );
}

/// systemd-oomd kills the daemon and its panes at once, and an exit can still reach the disk.
/// Everything here happened an hour ago: the start that follows a kill may be late.
#[tokio::test]
async fn ends_just_before_a_kill_of_the_daemon_are_interrupted() {
    let host = Host::new();
    let daemon = host.start();
    let killed_at = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let killed_at_ms = killed_at
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let exited = |id: &str, code: Option<i32>, before_ms: u64| {
        let mut record = host.pane(id);
        record.state = PaneState::Exited;
        record.exit_code = code;
        record.updated_at_ms = killed_at_ms - before_ms;
        record
    };
    let quit = |id: &str, before_ms: u64| {
        let mut record = host.pane(id);
        record.agent_type = Some("claude".into());
        record.provider_session = Some(conversation(id));
        record.agent_ended_at_ms = Some(killed_at_ms - before_ms);
        record.updated_at_ms = killed_at_ms - before_ms;
        record
    };
    let mut closed = exited("closed", None, 40);
    closed.state = PaneState::Closed;
    daemon
        .seed(vec![
            exited("signalled", None, 40),
            exited("failed", Some(137), 30),
            quit("agent", 20),
            exited("done", Some(0), 40),
            closed,
            exited("failed-before", Some(1), 300_000),
            quit("quit-before", 300_000),
        ])
        .await;
    daemon
        .publish(tabs(&[
            "signalled",
            "failed",
            "agent",
            "done",
            "closed",
            "failed-before",
            "quit-before",
        ]))
        .await;
    std::fs::File::options()
        .write(true)
        .open(host.root.path().join(PANE_RECORDS_FILE_NAME))
        .unwrap()
        .set_modified(killed_at)
        .unwrap();
    drop(daemon);

    let next = host.start();
    let start = GenerationStart {
        epoch: next.service.epoch,
        start: DaemonStart::Cold,
        crash_log: None,
        remote_sessions: host.root.path().join("remote_sessions.json"),
        previous_owner: None,
        held: Default::default(),
        predecessor_pids: Vec::new(),
    };
    let pending = Arc::new(read_generation(&next.service.pane_continuity, start));
    let generation = next.service.open_pane_generation_or_defer(pending).await;
    assert!(generation.is_some());
    next.service.plan_pane_recovery(false, generation).await;

    for id in ["signalled", "failed", "agent"] {
        assert_eq!(
            continuity(&next.record(id)),
            (
                PaneState::NotRunning,
                PaneContinuityState::Interrupted,
                Some(REASON_ENDED_AT_SHUTDOWN)
            ),
            "{id}"
        );
    }
    assert_eq!(next.record("agent").kind, PaneKind::Agent);
    assert_eq!(next.record("done").state, PaneState::Exited);
    assert_eq!(next.record("closed").state, PaneState::Closed);
    assert_eq!(next.record("failed-before").state, PaneState::Exited);
    // Its agent quit long before the kill: the shell that was left comes back as a shell.
    let shell = next.replacement("quit-before");
    assert_eq!(next.record(&shell).kind, PaneKind::Shell);
    assert_eq!(
        sessions(&next.layout()),
        ["signalled", "failed", "agent", shell.as_str()]
    );
}

/// Without it, the last write of an idle daemon would be an exit of long ago.
#[tokio::test]
async fn a_living_daemon_dates_its_records_until_it_hands_over() {
    let host = Host::new();
    let daemon = host.start();
    daemon.seed(vec![host.pane("a")]).await;
    let epoch = daemon.service.epoch;
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records_blocking(|file| {
            file.header.daemon_epoch = epoch;
            Ok::<_, Infallible>(())
        })
        .unwrap();
    let path = host.root.path().join(PANE_RECORDS_FILE_NAME);
    let content = std::fs::read(&path).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let age = || {
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::metadata(&path).unwrap().modified().unwrap()
    };
    let pass = || async {
        let mut passes = daemon.service.pane_records.sync_passes();
        let ended = passes.borrow_and_update().1;
        daemon.service.spawn_pane_record_sync();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            passes.wait_for(|passes| passes.1 > ended),
        )
        .await
        .expect("a pass in time")
        .unwrap();
    };

    let aged = age();
    pass().await;
    let dated = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(dated > aged + std::time::Duration::from_secs(3000));
    assert_eq!(std::fs::read(&path).unwrap(), content);

    daemon.service.pane_continuity.set_writes_closed(true);
    let aged = age();
    pass().await;
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), aged);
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
    first
        .seed(vec![queued_record, host.pane("elsewhere")])
        .await;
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
async fn a_handover_still_lists_leaves_without_a_record() {
    let host = Host::new();
    let first = host.start();
    first.seed(vec![host.pane("a")]).await;
    let paired = "daemon-session:host:1";
    let mut published = tabs(&["a"]);
    published[0].pane_tree = Some(split(vec![
        SharedPane::leaf("a", "a"),
        SharedPane::leaf("unknown", "unknown"),
        SharedPane::leaf("paired", paired),
    ]));
    first.publish(published).await;
    drop(first);

    let successor = host.start();
    let queued = successor
        .plan_after(true, PaneRecordsHeader::default())
        .await;

    assert!(queued.is_empty());
    assert_eq!(successor.record("a").state, PaneState::Running);
    assert_eq!(successor.layout().revision, 1);
    let recovery = &successor.service.recovery;
    assert!(recovery.orphan_continuity("unknown").is_some());
    for id in ["a", paired] {
        assert!(recovery.orphan_continuity(id).is_none(), "{id}");
    }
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
        assert!(
            daemon.service.recovery.orphan_continuity(id).is_none(),
            "{id}"
        );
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

/// Writes what the hub's role pane store keeps of a supervisor pane whose process is gone.
fn hub_role_pane(daemon: &Daemon, session_id: &str) {
    ferryx_daemon::daemon::role_panes::RolePanes::beside(&daemon.service.remote_sessions_path)
        .write(&ferryx_daemon::daemon::role_panes::RolePaneRecord {
            session_id: session_id.into(),
            role: ferryx_agent_control_proto::LaunchRole::Supervisor,
            agent: "claude".into(),
            conversation: Some("supervisor-conversation".into()),
            pid: 1,
            started: None,
            ended: None,
            self_exits: 0,
            unknown_resumed: false,
        })
        .unwrap();
}

#[tokio::test]
async fn a_role_pane_is_never_recorded_while_other_panes_are() {
    let host = Host::new();
    let daemon = host.start();
    hub_role_pane(&daemon, "role");
    let recorder = &daemon.service.pane_records;

    recorder.stage(host.pane("role"));
    recorder.stage(host.pane("shell"));
    recorder.flush_blocking().unwrap();
    recorder
        .adopt(vec![host.pane("role"), host.pane("taken")])
        .await;

    let records = &daemon.service.pane_continuity.records().records;
    assert!(!records.contains_key("role"));
    assert!(records.contains_key("shell"));
    assert!(records.contains_key("taken"));
    assert!(daemon.service.pane_continuity_of("role").is_none());
}

/// F1: a helper started by a role pane (which has no continuity record of its own) is recorded as
/// `Background` and stays hidden from people even after the role pane exits or the daemon crashes.
#[tokio::test]
async fn a_role_panes_helper_is_recorded_as_background_and_stays_hidden_after_crash() {
    let host = Host::new();
    let first = host.start();
    hub_role_pane(&first, "role");
    assert_eq!(
        first.service.pane_records.opener_below(Some("role")),
        ferryx_daemon::remote::machine_protocol::SessionOpener::Supervisor
    );
    let opener = first.service.pane_records.opener_below(Some("role"));
    first
        .service
        .pane_records
        .stage_spawned(host.pane("helper"), Some(opener));
    first
        .service
        .pane_records
        .stage_spawned(host.pane("shell"), None);
    first.service.pane_records.flush_blocking().unwrap();
    drop(first);

    let successor = host.start();
    successor.plan().await;
    let helper = successor.replacement("helper");
    let shell = successor.replacement("shell");

    assert!(successor.service.shown_to_people(&shell));
    assert!(!successor.service.shown_to_people(&helper));
    assert!(successor
        .service
        .pane_continuity_of(&helper)
        .is_none_or(|c| c.awaits_tab_in.is_none()));
}

#[tokio::test]
async fn a_restart_leaves_a_lost_role_pane_to_the_hub_and_restores_the_shell_beside_it() {
    let host = Host::new();
    let first = host.start();
    hub_role_pane(&first, "role");
    first.seed(vec![host.pane("shell")]).await;
    first.publish(tabs(&["role", "shell", "unknown"])).await;
    drop(first);

    let successor = host.start();
    let queued = successor.plan().await;

    let shell = successor.replacement("shell");
    let ids: Vec<_> = queued
        .iter()
        .map(|queued| queued.restore.session_id.clone())
        .collect();
    assert_eq!(ids, [shell.clone()]);
    // The role pane's leaf keeps its id: the hub's resume comes back under it.
    assert_eq!(
        sessions(&successor.layout()),
        ["role".to_string(), shell, "unknown".to_string()]
    );
    let recovery = &successor.service.recovery;
    assert!(recovery.orphan_continuity("role").is_none());
    assert!(recovery.orphan_continuity("unknown").is_some());
    assert!(successor.service.pane_continuity_of("role").is_none());
    let refused = successor
        .service
        .retry_pane_restore("role")
        .await
        .expect_err("only the hub resumes a role pane");
    assert_eq!(
        refused.code,
        ferryx_daemon::daemon::protocol::PANE_NOT_RESTORABLE
    );
    assert!(!successor
        .service
        .pane_continuity
        .records()
        .records
        .contains_key("role"));
    assert!(successor
        .service
        .terminal_service
        .list_sessions()
        .is_empty());
}

/// D-A: in the gap after a crash, neither a role pane waiting for the hub's resume nor a worker
/// waiting for its restore shows in a layout a client reads or in a listing a person reads; the
/// shell beside them does. The stored document keeps the role pane's leaf until a client writes.
#[tokio::test]
async fn the_supervisors_panes_show_nowhere_while_they_wait_after_a_crash() {
    let host = Host::new();
    let first = host.start();
    hub_role_pane(&first, "role");
    let mut worker = host.pane("worker");
    worker.client_request_id = "hub-worker".into();
    first.seed(vec![host.pane("shell"), worker]).await;
    first.publish(tabs(&["role", "shell", "worker"])).await;
    drop(first);

    let successor = host.start();
    successor.plan().await;
    let shell = successor.replacement("shell");
    let worker = successor.replacement("worker");

    let served = successor
        .service
        .read_layout("ws", None)
        .await
        .expect("the project's layout");
    assert_eq!(sessions(&served), [shell.clone()]);
    assert!(sessions(&successor.layout()).contains(&"role".to_string()));
    assert!(successor.service.shown_to_people(&shell));
    assert!(!successor.service.shown_to_people(&worker));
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

    /// A connection that has sent its handshake and layout read; the daemon may answer later.
    async fn ask_layout(socket: &Path) -> BufReader<tokio::net::UnixStream> {
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        for request in [
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: None,
            },
            DaemonRequest::LayoutGet {
                workspace_id: "ws".into(),
                worktree_key: None,
                after_revision: None,
                pending_leaves: Vec::new(),
                must_be_current: false,
            },
        ] {
            let mut line = serde_json::to_string(&request).unwrap();
            line.push('\n');
            stream.write_all(line.as_bytes()).await.unwrap();
        }
        BufReader::new(stream)
    }

    async fn layout_answer(mut stream: BufReader<tokio::net::UnixStream>) -> SharedLayout {
        let mut reply = None;
        for _ in 0..2 {
            let mut answer = String::new();
            tokio::time::timeout(BOUND, stream.read_line(&mut answer))
                .await
                .expect("answered in time")
                .unwrap();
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

        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *daemon.recovery.planning_gate.lock() = Some((reached_tx, release_rx));
        let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
        let running = tokio::spawn(
            Arc::clone(&server).run_server_with_handover_and_readiness(None, Some(ready_tx)),
        );
        tokio::time::timeout(BOUND, reached_rx)
            .await
            .expect("planning in time")
            .expect("planning");

        // Held before the plan: the main socket is bound and takes a request it must not have
        // answered from the old layout, and the pre-rename socket is not there yet.
        let main = ask_layout(&root.join("run/daemon.sock")).await;
        assert!(!root.join("legacy/daemon.sock").exists());
        assert!(ready_rx.try_recv().is_err());
        release_tx.send(()).unwrap();
        tokio::time::timeout(BOUND, ready_rx)
            .await
            .expect("ready in time")
            .expect("ready");

        let legacy = ask_layout(&root.join("legacy/daemon.sock")).await;
        for (socket, stream) in [("main", main), ("legacy", legacy)] {
            let layout = layout_answer(stream).await;
            let replacement = daemon.pane_continuity.records().records["lost"]
                .replacement_id
                .clone()
                .expect("replaced");
            assert_eq!(layout.revision, 2, "{socket}");
            assert_eq!(sessions(&layout), [replacement], "{socket}");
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
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // An exit status alone also passes when the filter matched no test.
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
    }
}

#[tokio::test]
async fn time_a_daemon_was_down_does_not_reset_the_attempts() {
    let host = Host::new();
    let daemon = host.start();
    let mut crashing = host.pane("crashing");
    crashing.attempts = 2;
    crashing.last_attempt_at_ms = Some(crashing.updated_at_ms - 3_600_000);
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

/// A pane child that led its own session, started an agent in the background and is gone, as
/// after a daemon died before it observed that agent. Returns the child's recorded identity and,
/// with `program`, the pipe the surviving program reads until it is dropped.
#[cfg(unix)]
pub(super) fn lost_leader(
    bin: &Path,
    program: Option<&str>,
) -> (PaneProcess, Option<std::process::ChildStdin>) {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    let script = program.map(|name| {
        let path = bin.join(name);
        std::fs::write(&path, "trap '' HUP\necho ready\nread _\n").unwrap();
        path
    });
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args([
            "-c",
            "read _; if [ -n \"$1\" ]; then exec 3<&0; /bin/sh \"$1\" <&3 & fi",
            "sh",
        ])
        .arg(script.as_deref().unwrap_or_else(|| Path::new("")))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    // SAFETY: setsid is async-signal-safe and runs in the child before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut leader = command.spawn().unwrap();
    let recorded = PaneProcess {
        pid: leader.id(),
        start_time: ferryx_foundation::util::process_start_time(leader.id()),
    };
    let mut input = leader.stdin.take().unwrap();
    std::io::Write::write_all(&mut input, b"go\n").unwrap();
    if program.is_some() {
        let mut ready = String::new();
        BufReader::new(leader.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
    }
    leader.wait().unwrap();
    (recorded, program.map(|_| input))
}

/// Right after a crash the panes' processes are ending, and none has a readable command then.
#[cfg(unix)]
#[tokio::test]
async fn unreadable_processes_get_time_to_end_and_hold_up_no_other_pane() {
    let host = Host::new();
    let daemon = host.start();
    daemon.wait_for_exits();
    let mut children = Vec::new();
    let mut panes = vec![host.pane("plain")];
    for name in ["ending", "stuck"] {
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "read _"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut pane = host.pane(name);
        pane.kind = PaneKind::Agent;
        pane.agent_type = Some("claude".into());
        pane.provider_session = Some(conversation(name));
        pane.processes = vec![PaneProcess {
            pid: child.id(),
            start_time: ferryx_foundation::util::process_start_time(child.id()),
        }];
        let unreadable = &daemon.service.recovery.unreadable_processes;
        unreadable.lock().insert(child.id());
        panes.push(pane);
        children.push(child);
    }
    daemon.seed(panes).await;
    let mut events = daemon.service.workspace_service.machine_events.subscribe();

    let queued = daemon.plan().await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].restore.recovered_from, "plain");
    // Not reaped until the end of the test, like a child of a daemon that is gone.
    drop(children[0].stdin.take());
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let settling = daemon.service.settle_pending_restores();
        tokio::pin!(settling);
        while daemon.record("ending").replacement_id.is_none() {
            tokio::select! {
                () = &mut settling => panic!("the ended pane waited for the other one"),
                event = events.recv() => drop(event.unwrap()),
            }
        }
    })
    .await
    .expect("restored in time");

    let restored = daemon.service.recovery.take_next().expect("queued");
    assert_eq!(restored.restore.recovered_from, "ending");
    assert!(daemon.service.recovery.take_next().is_none());
    assert_eq!(daemon.record("stuck").state, PaneState::Running);
    drop((queued, restored, daemon));

    // The same pane at the end of the bound.
    let daemon = host.start();
    let unreadable = &daemon.service.recovery.unreadable_processes;
    unreadable.lock().insert(children[1].id());
    daemon.plan().await;
    assert_eq!(daemon.record("stuck").state, PaneState::Running);
    assert!(daemon.settle().await.is_empty());
    assert_eq!(
        continuity(&daemon.record("stuck")),
        (
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
            Some(REASON_PROCESS_SURVIVED)
        )
    );
    for mut child in children {
        drop(child.stdin.take());
        child.wait().unwrap();
    }
}

/// Where pid 1 reaps nothing (a container without an init), what a dead daemon left stays listed.
#[cfg(unix)]
#[tokio::test]
async fn an_ended_agent_that_nobody_reaps_is_restored_at_once() {
    let host = Host::new();
    let daemon = host.start();
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "read _"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut pane = host.pane("unreaped");
    pane.kind = PaneKind::Agent;
    pane.agent_type = Some("claude".into());
    pane.provider_session = Some(conversation("unreaped"));
    pane.processes = vec![PaneProcess {
        pid: child.id(),
        start_time: ferryx_foundation::util::process_start_time(child.id()),
    }];
    daemon.seed(vec![pane]).await;
    drop(child.stdin.take());
    // SAFETY: a zeroed siginfo_t is valid; WNOWAIT leaves the child unreaped.
    let waited = unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    assert_eq!(waited, 0);

    let queued = daemon.plan().await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].restore.recovered_from, "unreaped");
    child.wait().unwrap();
}

/// A shell pane whose process ends only when its input is closed or it is signalled.
#[cfg(unix)]
fn waiting_shell(host: &Host) -> (PaneRecord, std::process::Child) {
    let child = std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut pane = host.pane("waiting");
    pane.processes = vec![PaneProcess {
        pid: child.id(),
        start_time: ferryx_foundation::util::process_start_time(child.id()),
    }];
    (pane, child)
}

#[cfg(unix)]
#[tokio::test]
async fn a_close_during_the_wait_for_an_exit_ends_the_pane_for_good() {
    let bound = std::time::Duration::from_secs(30);
    let host = Host::new();
    let daemon = host.start();
    daemon.wait_for_exits();
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.args(["-c", "exec sleep 60"]);
    daemon.service.set_test_shell_command(command);
    let (pane, mut child) = waiting_shell(&host);
    daemon.seed(vec![pane]).await;
    assert!(daemon.plan().await.is_empty());
    let restoring = tokio::spawn(Arc::clone(&daemon.service).run_pane_restores());
    tokio::time::timeout(bound, daemon.service.recovery.awaiting_exits.notified())
        .await
        .expect("waiting for the exit");

    // Keeps its input open, so that only the close ends it.
    let input = child.stdin.take();
    let reaped = tokio::task::spawn_blocking(move || child.wait().unwrap());
    let closed =
        daemon
            .service
            .close_machine(ferryx_daemon::daemon::session_service::MachineClose {
                device: "phone",
                request: "close-waiting",
                digest: "close",
                id: "waiting",
                expected_epoch: Epoch(daemon.service.epoch),
                remove_panes: true,
                check: Arc::new(|| Ok(())),
            });
    tokio::time::timeout(bound, closed)
        .await
        .expect("the close returned")
        .unwrap();
    tokio::time::timeout(bound, reaped)
        .await
        .expect("the process ended")
        .unwrap();
    tokio::time::timeout(bound, restoring)
        .await
        .expect("nothing is left to restore")
        .unwrap();
    drop(input);

    let current = daemon.service.pane_records.current_id("waiting");
    assert_eq!(daemon.record(&current).state, PaneState::Closed);
    assert!(daemon.service.terminal_service.list_sessions().is_empty());
    drop(daemon);
    let next = host.start();
    assert!(next.plan().await.is_empty());
    assert!(next.settle().await.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_stop_or_handover_during_the_wait_leaves_the_pane_to_the_next_start() {
    let bound = std::time::Duration::from_secs(30);
    for handover in [false, true] {
        let host = Host::new();
        let daemon = host.start();
        daemon.wait_for_exits();
        let (pane, mut child) = waiting_shell(&host);
        daemon.seed(vec![pane]).await;
        assert!(daemon.plan().await.is_empty());
        let recovery = &daemon.service.recovery;
        tokio::time::timeout(bound, async {
            let settling = daemon.service.settle_pending_restores();
            tokio::pin!(settling);
            tokio::select! {
                () = &mut settling => panic!("settled beside a living process"),
                () = recovery.awaiting_exits.notified() => {}
            }
            if handover {
                let manager = &daemon._server.handover_manager;
                manager.force_prepared_for_test(host.root.path().join("legacy.sock"));
                daemon.service.pane_continuity.set_writes_closed(true);
            } else {
                daemon.service.pane_records.mark_stopping().await;
            }
            drop(child.stdin.take());
            if handover {
                tokio::select! {
                    () = &mut settling => panic!("settled during the handover"),
                    () = recovery.awaiting_reopen.notified() => {}
                }
            } else {
                settling.await;
            }
        })
        .await
        .expect("the wait ended");
        assert!(recovery.take_next().is_none(), "handover {handover}");
        child.wait().unwrap();
        drop(daemon);

        let next = host.start();
        let previous = next.service.pane_continuity.records().header.clone();
        let queued = next.plan_after(handover, previous).await;

        assert_eq!(queued.len(), 1, "handover {handover}");
        assert_eq!(queued[0].restore.recovered_from, "waiting");
    }
}

/// With nobody to reap it, an agent that exited is still listed in its pane's session.
#[cfg(unix)]
#[tokio::test]
async fn an_agent_seen_to_exit_is_no_survivor_while_the_session_still_lists_it() {
    let host = Host::new();
    let daemon = host.start();
    let bin = tempfile::tempdir().unwrap();
    let (leader, _running) = lost_leader(bin.path(), Some("claude"));
    let snapshot = ferryx_terminal::foreground::capture_process_snapshot().unwrap();
    let pid = snapshot
        .agents_in_session(leader.pid, "claude")
        .next()
        .expect("the agent is listed");
    daemon.service.recovery.exited.lock().push(PaneProcess {
        pid,
        start_time: ferryx_foundation::util::process_start_time(pid),
    });
    let mut lost = host.pane("lost");
    lost.kind = PaneKind::Agent;
    lost.agent_type = Some("claude".into());
    lost.provider_session = Some(conversation("11111111-1111-4111-8111-111111111111"));
    lost.processes = vec![leader];
    daemon.seed(vec![lost]).await;

    assert_eq!(daemon.plan().await.len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn only_an_agent_left_in_the_panes_session_counts_as_a_survivor() {
    // (program left behind, whether the recorded child pid now names another process, survives)
    for (program, reused, survives) in [
        (Some("claude"), false, true),
        (None, false, false),
        (Some("server"), false, false),
        (Some("claude"), true, false),
    ] {
        let host = Host::new();
        let daemon = host.start();
        let bin = tempfile::tempdir().unwrap();
        let (mut leader, _running) = lost_leader(bin.path(), program);
        if reused {
            // This test process holds the pid, with another start than the recorded one.
            leader = PaneProcess {
                pid: std::process::id(),
                start_time: Some(1),
            };
        }
        let mut lost = host.pane("lost");
        lost.kind = PaneKind::Agent;
        lost.agent_type = Some("claude".into());
        lost.provider_session = Some(conversation("11111111-1111-4111-8111-111111111111"));
        lost.processes = vec![leader];
        daemon.seed(vec![lost]).await;

        let queued = daemon.plan().await;
        assert!(daemon.settle().await.is_empty());

        assert_eq!(queued.is_empty(), survives, "{program:?} {reused}");
        if survives {
            assert_eq!(
                continuity(&daemon.record("lost")),
                (
                    PaneState::NotRunning,
                    PaneContinuityState::Interrupted,
                    Some(REASON_PROCESS_SURVIVED)
                )
            );
        }
    }
}
