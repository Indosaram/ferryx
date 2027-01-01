//! Reopening interrupted shells and `RetryPaneRestore`. Every wait is on the restore itself or on
//! the pane's output, never on timing.
use super::single_resumer::{Gateway, EPOCH};
use ferryx_daemon::daemon::pane_continuity::records::SpawnedPane;
use ferryx_daemon::daemon::pane_continuity::shell::{REASON_CWD_MISSING, REASON_SPAWN_FAILED};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneKind, PaneProcess, PaneRecord, PaneRecordsHeader, PaneState, PANE_RECORDS_FILE_NAME,
};
use ferryx_daemon::daemon::protocol::{DaemonResponse, PaneContinuityState};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::DaemonSessionService;
use ferryx_daemon::remote::machine_operation_journal::MachineSession;
use ferryx_daemon::remote::machine_protocol::{
    ExitMetadata, RemoteTerminalTarget, Session, SharedPane, SharedTab,
};
use ferryx_foundation::scoped_contracts::Epoch;
use std::{convert::Infallible, path::Path, sync::Arc, time::Duration};

const BOUND: Duration = Duration::from_secs(30);
const NOTICE: &str = "[Ferryx:";

struct Daemon {
    service: Arc<DaemonSessionService>,
    server: DaemonServer,
    root: tempfile::TempDir,
    repo: tempfile::TempDir,
}

impl Daemon {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .arg("init")
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(init.status.success());
        Self::start(root, repo)
    }

    /// A daemon over the state kept in `root`.
    fn start(root: tempfile::TempDir, repo: tempfile::TempDir) -> Self {
        let server = DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        server
            .handle_register_workspace("ws", repo.path().to_str().unwrap())
            .unwrap();
        let service = server.session_service.clone();
        // A shell that says when it is up and echoes whatever it is sent.
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "echo shell-started; exec cat"]);
        service.set_test_shell_command(command);
        Self {
            service,
            server,
            root,
            repo,
        }
    }

    /// Ends this daemon as a crash would, with nothing more written, and starts the next one.
    async fn crash(self) -> Self {
        self.service.pane_continuity.set_writes_closed(true);
        for session_id in self.service.terminal_service.list_sessions() {
            self.service
                .terminal_service
                .close_session(&session_id)
                .await
                .unwrap();
        }
        let Self { root, repo, .. } = self;
        Self::start(root, repo)
    }

    async fn seed(&self, record: PaneRecord) {
        let Ok(()) = self
            .service
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(record.session_id.clone(), record);
                Ok::<_, Infallible>(())
            })
            .await
            .unwrap();
    }

    async fn publish(&self, session_id: &str) {
        let tab = SharedTab {
            content: None,
            id: "tab".into(),
            kind: "terminal".into(),
            label: "tab".into(),
            pinned: false,
            custom_label: None,
            unpinned: false,
            pane_tree: Some(SharedPane::leaf("leaf", session_id)),
        };
        self.service.put_layout("ws", 0, vec![tab]).await.unwrap();
    }

    fn published(&self) -> String {
        match &self.service.layout("ws").tabs[0].pane_tree {
            Some(SharedPane::Leaf {
                backend_session_id, ..
            }) => backend_session_id.clone(),
            other => panic!("unexpected tree: {other:?}"),
        }
    }

    async fn plan(&self) {
        self.service
            .plan_pane_recovery(
                false,
                Some(super::recovery::left(PaneRecordsHeader::default())),
            )
            .await;
    }

    async fn restore(&self) {
        tokio::time::timeout(BOUND, Arc::clone(&self.service).run_pane_restores())
            .await
            .expect("restored in time");
    }

    fn record(&self, session_id: &str) -> PaneRecord {
        self.service.pane_continuity.records().records[session_id].clone()
    }

    fn current(&self, session_id: &str) -> PaneRecord {
        self.record(&self.service.pane_records.current_id(session_id))
    }

    /// The pane's history from its first byte, read on until `done`.
    async fn output(&self, session_id: &str, done: impl Fn(&str) -> bool) -> String {
        let mut attachment = self
            .service
            .terminal_service
            .attach_with_sequence(session_id, None)
            .unwrap();
        let mut bytes = attachment.snapshot.history.clone();
        tokio::time::timeout(BOUND, async {
            while !done(&String::from_utf8_lossy(&bytes)) {
                let chunk = attachment.receiver.recv().await.expect("output");
                bytes.extend_from_slice(&chunk.bytes);
            }
        })
        .await
        .expect("the output arrived");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn close_all(&self) {
        for session_id in self.service.terminal_service.list_sessions() {
            self.service.handle_close(&session_id).await.unwrap();
        }
    }
}

fn shell(session_id: &str, cwd: &Path) -> PaneRecord {
    SpawnedPane {
        session_id,
        workspace_id: "ws",
        worktree: None,
        cwd: cwd.to_string_lossy().into_owned(),
        size: (200, 24),
        client_request_id: session_id,
        account_id: None,
        shell: None,
        startup: None,
        pid: None,
        restore: None,
    }
    .into_record()
}

/// A pane parked after its process was lost.
fn failed(session_id: &str, cwd: &Path) -> PaneRecord {
    let mut record = shell(session_id, cwd);
    record.state = PaneState::NotRunning;
    record.continuity.state = PaneContinuityState::Failed;
    record.processes = vec![PaneProcess {
        pid: u32::MAX,
        start_time: Some(1),
    }];
    record.attempts = 2;
    record
}

#[tokio::test]
async fn a_lost_shell_reopens_in_its_directory_with_a_notice_and_no_input() {
    let daemon = Daemon::new();
    let outside = tempfile::tempdir().unwrap();
    let cwd = outside.path().canonicalize().unwrap();
    daemon.seed(shell("lost", &cwd)).await;
    daemon.plan().await;
    daemon.restore().await;

    let record = daemon.current("lost");
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(record.continuity.state, PaneContinuityState::Interrupted);
    assert_eq!(Path::new(&record.cwd), cwd);
    assert_eq!(record.attempts, 1);

    let id = record.session_id;
    daemon
        .output(&id, |text| text.contains("shell-started"))
        .await;
    daemon
        .service
        .terminal_service
        .write_input(&id, b"sentinel\n")
        .unwrap();
    // The terminal's own echo, then cat's.
    let text = daemon
        .output(&id, |text| text.matches("sentinel").count() == 2)
        .await;
    let (notice, shell_output) = text.split_once("\r\n").expect("a notice line");
    assert!(notice.contains(NOTICE), "{text:?}");
    // Anything sent to the shell earlier would show up before the sentinel.
    assert!(
        shell_output.starts_with("shell-started\r\nsentinel"),
        "{text:?}"
    );

    let (replayed, _receiver) = daemon.service.terminal_service.attach(&id).unwrap();
    assert!(String::from_utf8_lossy(&replayed).contains(NOTICE));
    daemon.close_all().await;
}

#[tokio::test]
async fn a_deleted_directory_falls_back_to_the_root_and_says_so() {
    let daemon = Daemon::new();
    let gone = daemon.root.path().join("deleted-directory");
    daemon.seed(shell("lost", &gone)).await;
    daemon.plan().await;
    daemon.restore().await;

    let record = daemon.current("lost");
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(
        record.continuity.reason.as_deref(),
        Some(REASON_CWD_MISSING)
    );
    assert_eq!(
        Path::new(&record.cwd).canonicalize().unwrap(),
        daemon.repo.path().canonicalize().unwrap()
    );
    let text = daemon
        .output(&record.session_id, |text| text.contains("shell-started"))
        .await;
    assert!(text.contains("deleted-directory"), "{text:?}");
    assert!(
        text.contains(" UTC)."),
        "the notice names the time: {text:?}"
    );
    daemon.close_all().await;
}

#[tokio::test]
async fn a_deleted_directory_in_a_worktree_falls_back_to_that_worktree() {
    let daemon = Daemon::new();
    let repo = daemon.repo.path();
    let tree = repo.join(".ferryx-worktrees").join("ws").join("feature");
    let tree_arg = tree.to_str().unwrap();
    for args in [
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "-m",
            "i",
        ][..],
        &["worktree", "add", "-b", "ferryx/ws/feature", tree_arg][..],
    ] {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }
    let mut lost = shell("lost", &tree.join("deleted-directory"));
    lost.worktree = Some(ferryx_worktree::WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "feature".into(),
    });
    daemon.seed(lost).await;
    daemon.plan().await;
    daemon.restore().await;

    let record = daemon.current("lost");
    assert_eq!(
        Path::new(&record.cwd).canonicalize().unwrap(),
        tree.canonicalize().unwrap()
    );
    daemon.close_all().await;
}

#[tokio::test]
async fn input_to_a_replaced_id_is_refused_and_not_redirected() {
    let daemon = Daemon::new();
    let cwd = daemon.repo.path().to_path_buf();
    daemon.seed(shell("lost", &cwd)).await;
    daemon.plan().await;
    daemon.restore().await;

    let written =
        daemon
            .service
            .terminal_service
            .write_input_operation("lost", 0, b"stale-input\n".to_vec());
    let refused = match written {
        Ok(pending) => pending.await.is_err(),
        Err(_) => true,
    };

    assert!(refused);
    // Input arrives in order, so anything the replacement was sent before this shows first.
    let replacement = daemon.current("lost").session_id;
    daemon
        .service
        .terminal_service
        .write_input_operation(&replacement, 0, b"echo own-input\n".to_vec())
        .unwrap()
        .await
        .unwrap();
    let output = daemon
        .output(&replacement, |text| text.contains("own-input"))
        .await;
    assert!(!output.contains("stale-input"), "{output}");
    daemon.close_all().await;
}

#[tokio::test]
async fn retrying_a_failed_pane_twice_gives_one_session() {
    let daemon = Daemon::new();
    daemon.seed(failed("lost", daemon.repo.path())).await;
    daemon.publish("lost").await;

    let (first, second) = tokio::time::timeout(BOUND, async {
        tokio::join!(
            daemon.service.retry_pane_restore("lost"),
            daemon.service.retry_pane_restore("lost")
        )
    })
    .await
    .expect("retried in time");

    assert_eq!((first, second), (Ok(()), Ok(())));
    let record = daemon.current("lost");
    assert_ne!(record.session_id, "lost");
    assert_eq!(
        daemon.service.terminal_service.list_sessions(),
        [record.session_id.clone()]
    );
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(record.attempts, 1);
    assert_eq!(daemon.published(), record.session_id);
    daemon.close_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_reopened_shell_keeps_its_recorded_shell_and_falls_back_when_it_is_gone() {
    let daemon = Daemon::new();
    let gone = daemon.repo.path().join("no-such-shell");
    for (id, recorded, kept) in [
        ("kept", "/bin/sh".to_string(), Some("/bin/sh")),
        ("gone", gone.to_string_lossy().into_owned(), None),
    ] {
        let mut record = failed(id, daemon.repo.path());
        record.shell = Some(recorded);
        daemon.seed(record).await;
        tokio::time::timeout(BOUND, daemon.service.retry_pane_restore(id))
            .await
            .expect("retried in time")
            .unwrap();
        let record = daemon.current(id);
        assert_eq!(record.state, PaneState::Running, "{id}");
        assert_eq!(record.shell.as_deref(), kept, "{id}");
    }
    daemon.close_all().await;
}

#[test]
fn a_record_written_without_a_shell_reads_as_the_default() {
    let mut value = serde_json::to_value(shell("old", Path::new("/work"))).unwrap();
    assert!(value.get("shell").is_none());
    let old: PaneRecord = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(old.shell, None);
    value["shell"] = "cmd".into();
    let new: PaneRecord = serde_json::from_value(value).unwrap();
    assert_eq!(new.shell.as_deref(), Some("cmd"));
}

/// What the session route adds to a not-found answer: only a recorded end stops a client's resume.
#[tokio::test]
async fn only_a_recorded_end_is_named_for_a_missing_pane() {
    let daemon = Daemon::new();
    for (id, state) in [("closed", PaneState::Closed), ("exited", PaneState::Exited)] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
    }
    daemon.seed(failed("parked", daemon.repo.path())).await;

    for (id, end) in [
        ("closed", Some("closed")),
        ("exited", Some("exited")),
        ("parked", None),
        ("unknown", None),
    ] {
        let named = daemon.service.ended_pane(id).map(|ended| ended.end);
        assert_eq!(named, end, "{id}");
    }
}

/// What the local daemon adds to its own not-found answer. A pane whose state it holds but cannot
/// name as ended gets neither detail.
#[tokio::test]
async fn a_local_not_found_answer_names_a_recorded_end_a_sleeping_pane_and_a_lost_one() {
    let daemon = Daemon::new();
    for (id, state) in [
        ("closed", PaneState::Closed),
        ("exited", PaneState::Exited),
        ("asleep", PaneState::Hibernated),
        ("closing", PaneState::Closing),
    ] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
    }

    for (id, ended, record) in [
        ("closed", Some("closed"), None),
        ("exited", Some("exited"), None),
        ("asleep", None, Some("hibernated")),
        ("closing", None, None),
        ("unknown", None, Some("none")),
    ] {
        match daemon.server.describe_session_identity(id).await {
            DaemonResponse::Error { code, details, .. } => {
                assert_eq!(code.as_deref(), Some("SESSION_NOT_FOUND"), "{id}");
                let details = details.unwrap();
                assert_eq!(details["paneEnded"].as_str(), ended, "{id}");
                assert_eq!(details["paneRecord"].as_str(), record, "{id}");
            }
            other => panic!("unexpected answer for {id}: {other:?}"),
        }
    }
}

/// The plan can turn a pane that died with the machine into a retryable one, so until it is
/// written an exit is not named as an end: a window would drop the tab.
#[tokio::test]
async fn an_exit_is_named_only_once_recovery_is_planned() {
    let daemon = Daemon::new();
    for (id, state) in [("closed", PaneState::Closed), ("exited", PaneState::Exited)] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
    }
    let gateway = Gateway::start(&daemon.server).await;
    // A file cannot be renamed over a directory.
    let path = daemon.root.path().join(PANE_RECORDS_FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    daemon.plan().await;

    for (planned, id, ended) in [
        (false, "closed", Some("closed")),
        (false, "exited", None),
        (true, "closed", Some("closed")),
        (true, "exited", Some("exited")),
    ] {
        if planned && path.is_dir() {
            std::fs::remove_dir(&path).unwrap();
            tokio::time::timeout(BOUND, daemon.service.settle_pending_restores())
                .await
                .expect("planned in time");
        }
        let named = daemon.service.ended_pane(id).map(|ended| ended.end);
        assert_eq!(named, ended, "{id}, {planned}");
        match daemon.server.describe_session_identity(id).await {
            DaemonResponse::Error { details, .. } => {
                let details = details.unwrap();
                assert_eq!(details["paneEnded"].as_str(), ended, "{id}, {planned}");
                // Nor as a pane without a record.
                assert_eq!(details["paneRecord"].as_str(), None, "{id}, {planned}");
            }
            other => panic!("unexpected answer for {id}: {other:?}"),
        }
        let (_, body) = gateway.get(&format!("/api/v1/sessions/{id}")).await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["error"]["details"]["paneEnded"].as_str(),
            ended,
            "{id}, {planned}: {body}"
        );
    }
}

/// A session of another machine's desktop whose exit the machine journal holds.
fn journal_exit(daemon: &Daemon, session_id: &str, code: Option<i32>) {
    let session = Session {
        title: None,
        agent_type: None,
        target: RemoteTerminalTarget {
            machine_id: "machine".into(),
            daemon_epoch: Epoch(EPOCH),
            session_id: session_id.into(),
        },
        workspace_id: "ws".into(),
        worktree: None,
        cwd: daemon.repo.path().to_string_lossy().into_owned(),
        cols: 80,
        rows: 24,
        running: false,
        provider_session: None,
        start_sequence: Epoch(0),
        end_sequence: Epoch(0),
        pid: None,
        thread_title: None,
        tab_name: None,
        foreground: None,
        launch_provider_session: None,
        continuity: None,
    };
    daemon
        .service
        .workspace_service
        .journal
        .save_session(MachineSession {
            creator_device: "device".into(),
            session,
            exit: Some(ExitMetadata { code, signal: None }),
            agent_stamps: None,
        })
        .unwrap();
}

/// The machine journal keeps the exit too, and does not know that the plan may bring the pane
/// back. A close, and an exit this daemon saw itself, are named at once.
#[tokio::test]
async fn a_journaled_exit_is_named_only_once_recovery_is_planned() {
    let daemon = Daemon::new();
    for (id, state) in [("closed", PaneState::Closed), ("exited", PaneState::Exited)] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
        journal_exit(&daemon, id, Some(1));
    }
    let gateway = Gateway::start(&daemon.server).await;
    let path = daemon.root.path().join(PANE_RECORDS_FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    daemon.plan().await;
    // Opened since, and ended.
    let recorder = &daemon.service.pane_records;
    recorder.stage(shell("now", daemon.repo.path()));
    recorder.process_ended("now", Some(1), false).await;
    journal_exit(&daemon, "now", Some(1));

    for planned in [false, true] {
        if planned {
            std::fs::remove_dir(&path).unwrap();
            tokio::time::timeout(BOUND, daemon.service.settle_pending_restores())
                .await
                .expect("planned in time");
        }
        for id in ["closed", "exited", "now"] {
            let named = planned || id != "exited";
            let (status, body) = gateway.get(&format!("/api/v1/sessions/{id}")).await;
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            if named {
                assert_eq!(status, 200, "{id}, {planned}: {body}");
                assert_eq!(body["status"], "exited", "{id}, {planned}");
                // The journal keeps the crash's code after a person closed the pane.
                let returns = &body["session"]["continuity"]["mayReturn"];
                assert_eq!(returns, &serde_json::json!(id != "closed"), "{id}: {body}");
            } else {
                assert_eq!(status, 503, "{id}, {planned}: {body}");
                assert_eq!(body["error"]["code"], "MACHINE_SERVICE_UNAVAILABLE");
            }

            let (_, refusal) = gateway.refused_attach(id, EPOCH, false).await;
            let expected = if named {
                "SESSION_EXPIRED"
            } else {
                "MACHINE_SERVICE_UNAVAILABLE"
            };
            assert_eq!(refusal, expected, "{id}, {planned}");
        }

        let list = daemon.service.machine_sessions_routed(Epoch(EPOCH)).await;
        let list = serde_json::to_value(list.unwrap()).unwrap();
        let listed = list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["target"]["sessionId"] == "exited");
        assert_eq!(listed, planned, "{list}");
        let completeness = if planned { "complete" } else { "partial" };
        assert_eq!(list["completeness"], completeness);
    }
}

/// The answer about an ended pane says whether a later start can offer it again, by the rule the
/// plan follows, and it says so at once.
#[tokio::test]
async fn an_ended_pane_says_whether_it_may_return() {
    let daemon = Daemon::new();
    daemon.plan().await;
    let gateway = Gateway::start(&daemon.server).await;
    let recorder = &daemon.service.pane_records;
    for (id, kind, code, may_return) in [
        ("crashed", PaneKind::Agent, Some(1), true),
        ("signalled", PaneKind::Agent, None, true),
        ("quit", PaneKind::Agent, Some(0), false),
        ("shell-crashed", PaneKind::Shell, Some(1), true),
        ("shell-quit", PaneKind::Shell, Some(0), false),
    ] {
        let mut record = shell(id, daemon.repo.path());
        record.kind = kind;
        recorder.stage(record);
        recorder.process_ended(id, code, false).await;

        let ended = daemon.service.ended_pane(id).expect("a recorded end");
        assert_eq!(
            (ended.end, ended.may_return),
            ("exited", may_return),
            "{id}"
        );

        // This computer's own desktop, then another machine's without and with a journaled exit.
        match daemon.server.describe_session_identity(id).await {
            DaemonResponse::Error { details, .. } => {
                assert_eq!(details.unwrap()["paneMayReturn"], may_return, "{id}");
            }
            other => panic!("unexpected answer for {id}: {other:?}"),
        }
        let path = format!("/api/v1/sessions/{id}");
        let (_, body) = gateway.get(&path).await;
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        let details = &body["error"]["details"];
        assert_eq!(details["paneMayReturn"], may_return, "{id}: {body}");

        journal_exit(&daemon, id, code);
        let (status, body) = gateway.get(&path).await;
        assert_eq!(status, 200, "{id}: {body}");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["status"], "exited", "{id}");
        let continuity = &body["session"]["continuity"];
        assert_eq!(continuity["mayReturn"], may_return, "{id}: {body}");
    }

    let mut closed = shell("closed", daemon.repo.path());
    closed.state = PaneState::Closed;
    daemon.seed(closed).await;
    let ended = daemon.service.ended_pane("closed").unwrap();
    assert_eq!((ended.end, ended.may_return), ("closed", false));
}

/// An exit during the shutdown is not recorded: the pane still reads as running, and the next
/// start brings it back.
#[tokio::test]
async fn a_stopping_daemon_names_no_pane_as_ended() {
    let daemon = Daemon::new();
    daemon.plan().await;
    let gateway = Gateway::start(&daemon.server).await;
    for (id, state) in [("open", PaneState::Running), ("closed", PaneState::Closed)] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
    }
    for (stopping, open, completeness) in [
        (false, "SESSION_EXPIRED", "complete"),
        (true, "MACHINE_SERVICE_UNAVAILABLE", "partial"),
    ] {
        if stopping {
            daemon.service.pane_records.mark_stopping().await;
        }
        for (id, expected) in [("open", open), ("closed", "SESSION_EXPIRED")] {
            let (_, refusal) = gateway.refused_attach(id, EPOCH, false).await;
            assert_eq!(refusal, expected, "{id}, stopping {stopping}");
        }
        let list = daemon.service.machine_sessions_routed(Epoch(EPOCH)).await;
        let list = serde_json::to_value(list.unwrap()).unwrap();
        assert_eq!(list["completeness"], completeness);
    }
}

#[tokio::test]
async fn retry_refuses_closed_exited_agent_and_unknown_panes() {
    let daemon = Daemon::new();
    for (id, state) in [("closed", PaneState::Closed), ("exited", PaneState::Exited)] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
    }
    let mut agent = failed("agent", daemon.repo.path());
    agent.kind = PaneKind::Agent;
    daemon.seed(agent).await;

    for id in ["closed", "exited", "agent", "unknown"] {
        assert!(daemon.service.retry_pane_restore(id).await.is_err(), "{id}");
    }
    assert!(daemon.service.terminal_service.list_sessions().is_empty());
}

#[tokio::test]
async fn retrying_a_leaf_without_a_record_opens_a_shell_and_records_it() {
    let daemon = Daemon::new();
    daemon.publish("orphan").await;
    daemon.plan().await;

    tokio::time::timeout(BOUND, daemon.service.retry_pane_restore("orphan"))
        .await
        .expect("retried in time")
        .unwrap();

    let record = daemon.current("orphan");
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(record.workspace_id, "ws");
    assert_eq!(daemon.published(), record.session_id);
    assert!(daemon
        .service
        .recovery
        .orphan_continuity("orphan")
        .is_none());
    daemon.close_all().await;
}

#[tokio::test]
async fn a_shell_that_cannot_open_stays_in_the_layout_as_failed() {
    let daemon = Daemon::new();
    *daemon.service.local_spawn_hook.lock() = Some(Arc::new(|_: &str| Err("no pty".to_string())));
    daemon.seed(shell("lost", daemon.repo.path())).await;
    daemon.publish("lost").await;
    daemon.plan().await;
    daemon.restore().await;

    let record = daemon.current("lost");
    assert_eq!(record.state, PaneState::NotRunning);
    assert_eq!(record.continuity.state, PaneContinuityState::Failed);
    assert_eq!(
        record.continuity.reason.as_deref(),
        Some(REASON_SPAWN_FAILED)
    );
    assert_eq!(daemon.published(), record.session_id);
}

/// Whether an event already published asks clients to read the rows of `session_id` again.
fn invalidated(
    events: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
    session_id: &str,
) -> bool {
    std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| event["type"] == "inventoryInvalidated" && event["sessionId"] == session_id)
}

#[tokio::test]
async fn a_restore_that_succeeds_tells_clients_to_read_the_rows_again() {
    let daemon = Daemon::new();
    daemon.seed(shell("lost", daemon.repo.path())).await;
    daemon.publish("lost").await;
    daemon.plan().await;
    let mut events = daemon.service.workspace_service.machine_events.subscribe();
    let mut desktop = daemon.service.remote_event_tx.subscribe();

    daemon.restore().await;

    let record = daemon.current("lost");
    assert_eq!(record.state, PaneState::Running);
    assert!(invalidated(&mut events, &record.session_id));
    assert!(std::iter::from_fn(|| desktop.try_recv().ok()).any(|event| {
        event.event == "local_panes_changed" && event.payload["sessionId"] == record.session_id
    }));
    daemon.close_all().await;
}

#[tokio::test]
async fn a_restore_that_fails_tells_clients_to_read_the_rows_again() {
    let daemon = Daemon::new();
    *daemon.service.local_spawn_hook.lock() = Some(Arc::new(|_: &str| Err("no pty".to_string())));
    daemon.seed(shell("lost", daemon.repo.path())).await;
    daemon.publish("lost").await;
    daemon.plan().await;
    let mut events = daemon.service.workspace_service.machine_events.subscribe();

    daemon.restore().await;

    let record = daemon.current("lost");
    assert_eq!(record.continuity.state, PaneContinuityState::Failed);
    assert!(invalidated(&mut events, &record.session_id));
}

#[tokio::test]
async fn a_restore_refused_by_a_handover_uses_no_attempt() {
    let daemon = Daemon::new();
    daemon.seed(shell("lost", daemon.repo.path())).await;
    daemon.plan().await;
    daemon
        .server
        .handover_manager
        .force_prepared_for_test(daemon.root.path().join("legacy.sock"));

    let restoring = Arc::clone(&daemon.service).run_pane_restores();
    tokio::pin!(restoring);
    assert!(futures_util::poll!(&mut restoring).is_pending());
    assert_eq!(daemon.current("lost").attempts, 0);
    assert!(daemon.service.terminal_service.list_sessions().is_empty());

    daemon.server.handover_manager.abort_handover().unwrap();
    tokio::time::timeout(BOUND, restoring)
        .await
        .expect("restored once the gate reopened");
    let record = daemon.current("lost");
    assert_eq!(record.state, PaneState::Running);
    assert_eq!(record.attempts, 1);
    daemon.close_all().await;
}

/// What a crash leaves behind: the record still says running, and its process is gone.
async fn lose(daemon: &Daemon, session_id: &str) {
    let mut record = daemon.current(session_id);
    record.processes = vec![PaneProcess {
        pid: u32::MAX,
        start_time: Some(1),
    }];
    daemon.seed(record).await;
}

#[tokio::test]
async fn a_pane_lost_in_two_crashes_fails_while_others_recover() {
    let mut daemon = Daemon::new();
    let cwd = daemon.repo.path().to_path_buf();
    daemon.seed(shell("bad", &cwd)).await;
    for attempt in 1..=2 {
        lose(&daemon, "bad").await;
        daemon.plan().await;
        daemon.restore().await;
        let bad = daemon.current("bad");
        assert_eq!((bad.state, bad.attempts), (PaneState::Running, attempt));
        daemon = daemon.crash().await;
    }
    lose(&daemon, "bad").await;
    let mut good = shell("good", &cwd);
    good.processes = vec![PaneProcess {
        pid: u32::MAX,
        start_time: Some(1),
    }];
    daemon.seed(good).await;

    daemon.plan().await;
    daemon.restore().await;

    let bad = daemon.current("bad");
    assert_eq!(bad.state, PaneState::NotRunning);
    assert_eq!(bad.continuity.state, PaneContinuityState::Failed);
    assert_eq!(daemon.current("good").state, PaneState::Running);
    daemon.close_all().await;
}

#[tokio::test]
async fn the_select_route_accepts_only_panes_this_host_holds_for_restore() {
    let daemon = Daemon::new();
    let other = tempfile::tempdir().unwrap();
    let init = std::process::Command::new("git")
        .arg("init")
        .current_dir(other.path())
        .output()
        .unwrap();
    assert!(init.status.success());
    daemon
        .server
        .handle_register_workspace("other", other.path().to_str().unwrap())
        .unwrap();
    daemon.seed(failed("failed", daemon.repo.path())).await;
    for (id, state) in [
        ("restoring", PaneState::Restoring),
        ("closed", PaneState::Closed),
        ("exited", PaneState::Exited),
    ] {
        let mut record = shell(id, daemon.repo.path());
        record.state = state;
        daemon.seed(record).await;
    }
    let gateway = Gateway::start(&daemon.server).await;

    for id in ["failed", "restoring"] {
        let (status, body) = gateway.select("ws", id).await;
        assert_eq!(status, 200, "{id}: {body}");
    }
    for (workspace, id) in [
        ("ws", "closed"),
        ("ws", "exited"),
        ("ws", "unknown"),
        ("other", "failed"),
        ("other", "restoring"),
    ] {
        let (status, body) = gateway.select(workspace, id).await;
        assert_eq!(status, 400, "{workspace}/{id}: {body}");
    }
}
