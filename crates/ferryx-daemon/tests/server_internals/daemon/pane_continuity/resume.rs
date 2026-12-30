//! Resuming lost agent panes. Each test runs in a child process whose home and `PATH` hold a stub
//! `claude` that records its arguments. Every wait is on the restore, the recorder's change signal
//! or the pane's output, never on timing.
use ferryx_daemon::daemon::pane_continuity::records::SpawnedPane;
use ferryx_daemon::daemon::pane_continuity::recovery::{
    REASON_AGENT_NOT_RESUMABLE, REASON_ATTEMPTS_EXHAUSTED,
};
use ferryx_daemon::daemon::pane_continuity::resume::{
    REASON_ACCOUNT_MISSING, REASON_AGENT_NOT_INSTALLED, REASON_CONVERSATION_MISSING,
    REASON_CWD_MISMATCH,
};
use ferryx_daemon::daemon::pane_continuity::shell::REASON_CWD_MISSING;
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneKind, PaneProcess, PaneRecord, PaneRecordsHeader, PaneState,
};
use ferryx_daemon::daemon::protocol::{
    AgentProviderSession, AgentProviderSessionKey, PaneContinuityState, TerminalStartup,
};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::{DaemonSessionService, SpawnOptions};
use std::{
    convert::Infallible,
    future::Future,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const BOUND: Duration = Duration::from_secs(60);
const CHILD_ROOT: &str = "FERRYX_PANE_RESUME_ROOT";

pub(super) struct Daemon {
    pub(super) service: Arc<DaemonSessionService>,
    pub(super) server: DaemonServer,
    home: PathBuf,
    pub(super) repo: PathBuf,
}

/// Runs `body` in a child process of this test binary with a private home and `PATH`.
pub(super) fn isolated<F: Future<Output = ()>>(name: &str, body: impl FnOnce(Daemon) -> F) {
    let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
        let root = tempfile::Builder::new()
            .prefix("fx-res-")
            .tempdir_in("/tmp")
            .unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let stub = bin.join("claude");
        std::fs::write(
            &stub,
            "#!/bin/sh\necho \"$@\" >> \"$HOME/argv.log\"\necho stub-ready\nexec sleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A login shell's profile may reset `PATH`; the stub stays first.
        std::fs::write(
            root.path().join(".profile"),
            "export PATH=\"$HOME/bin:$PATH\"\n",
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("daemon::pane_continuity::{name}"),
                "--exact",
                "--nocapture",
            ])
            .env(CHILD_ROOT, root.path())
            .env("HOME", root.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SHELL", "/bin/sh")
            .env("FERRYX_DATA_DIR", root.path().join("data"))
            .env("FERRYX_RUNTIME_DIR", root.path().join("run"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .expect("run the child test");
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{log}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let repo = root.join("repo");
            std::fs::create_dir(&repo).unwrap();
            let init = std::process::Command::new("git")
                .arg("init")
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(init.status.success());
            let server = DaemonServer::new_with_paths(
                Some(root.join("state/config")),
                Some(root.join("state/auth")),
            );
            server
                .handle_register_workspace("ws", repo.to_str().unwrap())
                .unwrap();
            let daemon = Daemon {
                service: server.session_service.clone(),
                server,
                repo: repo.canonicalize().unwrap(),
                home: root.clone(),
            };
            tokio::time::timeout(BOUND, body(daemon))
                .await
                .expect("the test finished in time");
        });
}

pub(super) fn conversation(id: &str) -> AgentProviderSession {
    AgentProviderSession {
        launcher: None,
        key: AgentProviderSessionKey::SessionId,
        id: id.into(),
        transcript_path: None,
    }
}

impl Daemon {
    /// Writes the store record that proves conversation `id` ran in `cwd`.
    pub(super) fn store(&self, id: &str, cwd: &Path) {
        let directory = self.home.join(".claude/projects/-project");
        std::fs::create_dir_all(&directory).unwrap();
        let row = serde_json::json!({
            "type": "user", "uuid": "a", "parentUuid": null, "sessionId": id, "cwd": cwd,
            "version": "2.1.251",
            "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
        });
        std::fs::write(directory.join(format!("{id}.jsonl")), format!("{row}\n")).unwrap();
    }

    pub(super) fn agent(&self, session_id: &str, conversation_id: &str) -> PaneRecord {
        let startup = TerminalStartup::AgentResume {
            agent_type: "claude".into(),
            provider_session: conversation(conversation_id),
            profile: None,
        };
        SpawnedPane {
            session_id,
            workspace_id: "ws",
            worktree: None,
            cwd: self.repo.to_string_lossy().into_owned(),
            size: (80, 24),
            client_request_id: session_id,
            account_id: None,
            shell: None,
            startup: Some(&startup),
            pid: None,
            restore: None,
        }
        .into_record()
    }

    pub(super) async fn seed(&self, records: Vec<PaneRecord>) {
        let Ok(()) = self
            .service
            .pane_continuity
            .update_records(move |file| {
                for record in records {
                    file.records.insert(record.session_id.clone(), record);
                }
                Ok::<_, Infallible>(())
            })
            .await
            .unwrap();
    }

    pub(super) async fn plan(&self) {
        self.service
            .plan_pane_recovery(
                false,
                Some(super::recovery::left(PaneRecordsHeader::default())),
            )
            .await;
    }

    pub(super) async fn restore(&self) {
        Arc::clone(&self.service).run_pane_restores().await;
    }

    /// Ends the daemon with its records as they are and starts the next one on the same state.
    async fn crash(self) -> Self {
        self.service.pane_continuity.set_writes_closed(true);
        for session_id in self.service.terminal_service.list_sessions() {
            self.service
                .terminal_service
                .close_session(&session_id)
                .await
                .unwrap();
        }
        let server = DaemonServer::new_with_paths(
            Some(self.home.join("state/config")),
            Some(self.home.join("state/auth")),
        );
        server
            .handle_register_workspace("ws", self.repo.to_str().unwrap())
            .unwrap();
        Self {
            service: server.session_service.clone(),
            server,
            home: self.home,
            repo: self.repo,
        }
    }

    /// Makes the pane's recorded process one that no longer runs.
    async fn lose(&self, session_id: &str) {
        let mut record = self.current(session_id);
        record.processes = vec![PaneProcess {
            pid: u32::MAX,
            start_time: Some(1),
        }];
        self.seed(vec![record]).await;
    }

    pub(super) fn current(&self, session_id: &str) -> PaneRecord {
        let id = self.service.pane_records.current_id(session_id);
        self.service.pane_continuity.records().records[&id].clone()
    }

    pub(super) async fn ready(&self, session_id: &str) {
        let mut attachment = self
            .service
            .terminal_service
            .attach_with_sequence(session_id, None)
            .unwrap();
        let mut bytes = attachment.snapshot.history.clone();
        while !String::from_utf8_lossy(&bytes).contains("stub-ready") {
            let chunk = attachment.receiver.recv().await.expect("output");
            bytes.extend_from_slice(&chunk.bytes);
        }
    }

    pub(super) fn launches(&self) -> Vec<String> {
        std::fs::read_to_string(self.home.join("argv.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(super) async fn close_all(&self) {
        for session_id in self.service.terminal_service.list_sessions() {
            self.service.handle_close(&session_id).await.unwrap();
        }
    }
}

pub(super) fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[test]
fn lost_agent_panes_resume_once_each_three_at_a_time() {
    isolated(
        "resume::lost_agent_panes_resume_once_each_three_at_a_time",
        |daemon| async move {
            let panes: Vec<(String, String)> =
                (0..5).map(|n| (format!("lost-{n}"), uuid())).collect();
            for (_, id) in &panes {
                daemon.store(id, &daemon.repo);
            }
            daemon
                .seed(
                    panes
                        .iter()
                        .map(|(pane, id)| daemon.agent(pane, id))
                        .collect(),
                )
                .await;
            daemon.plan().await;
            let (release, held) = std::sync::mpsc::channel::<()>();
            let held = std::sync::Mutex::new(held);
            *daemon.service.local_spawn_hook.lock() = Some(Arc::new(move |_: &str| {
                // One message lets one spawn through; dropping the sender lets all through.
                let _ = held.lock().unwrap().recv();
                Ok(())
            }));

            let mut changed = daemon.service.pane_records.subscribe();
            let restoring = tokio::spawn(Arc::clone(&daemon.service).run_pane_restores());
            let counted = || {
                daemon
                    .service
                    .pane_continuity
                    .records()
                    .records
                    .values()
                    .filter(|record| record.replacement_id.is_none() && record.attempts == 1)
                    .count()
            };
            while counted() < 3 {
                changed.changed().await.unwrap();
            }
            assert_eq!(counted(), 3);
            // All that the limit admits leave the queue before the first is counted, and none can
            // finish yet, so a higher limit would have left fewer here.
            assert_eq!(daemon.service.recovery.queue_len(), 2);
            release.send(()).unwrap();
            while daemon.service.recovery.queue_len() == 2 {
                changed.changed().await.unwrap();
            }
            // The place of the one that finished went to one more.
            assert_eq!(daemon.service.recovery.queue_len(), 1);
            let running = panes
                .iter()
                .filter(|(pane, _)| daemon.current(pane).state == PaneState::Running)
                .count();
            assert_eq!(running, 1);
            drop(release);
            restoring.await.unwrap();

            for (pane, id) in &panes {
                let record = daemon.current(pane);
                assert_eq!(record.state, PaneState::Running, "{pane}");
                assert_eq!(record.continuity.state, PaneContinuityState::Restored);
                assert_eq!(record.recovered_from.as_deref(), Some(pane.as_str()));
                daemon.ready(&record.session_id).await;
                assert_eq!(
                    daemon
                        .launches()
                        .iter()
                        .filter(|line| line.contains(id))
                        .count(),
                    1,
                    "{pane}"
                );
            }
            assert_eq!(daemon.service.spawn_claims.in_flight(), 0);
            daemon.close_all().await;
        },
    );
}

#[test]
fn two_panes_on_one_conversation_get_one_session() {
    isolated(
        "resume::two_panes_on_one_conversation_get_one_session",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            daemon
                .seed(vec![daemon.agent("a", &id), daemon.agent("b", &id)])
                .await;
            daemon.plan().await;
            daemon.restore().await;

            let (first, second) = (daemon.current("a"), daemon.current("b"));
            assert_eq!(first.session_id, second.session_id);
            daemon.ready(&first.session_id).await;
            assert_eq!(daemon.launches().len(), 1);
            assert_eq!(daemon.service.terminal_service.list_sessions().len(), 1);
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_conversation_that_is_already_live_takes_the_pane() {
    isolated(
        "resume::a_conversation_that_is_already_live_takes_the_pane",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let live = daemon
                .service
                .handle_spawn(
                    "client",
                    "ws",
                    SpawnOptions {
                        worktree: None,
                        cwd: Some(daemon.repo.to_string_lossy().into_owned()),
                        cols: 80,
                        rows: 24,
                        shell: None,
                    },
                    Some(TerminalStartup::AgentResume {
                        agent_type: "claude".into(),
                        provider_session: conversation(&id),
                        profile: None,
                    }),
                )
                .await
                .unwrap();
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;
            daemon.restore().await;

            assert_eq!(daemon.service.pane_records.current_id("lost"), live);
            daemon.ready(&live).await;
            assert_eq!(daemon.launches().len(), 1);
            daemon.close_all().await;
        },
    );
}

#[test]
fn every_unresumable_pane_says_why_and_keeps_no_claim() {
    isolated(
        "resume::every_unresumable_pane_says_why_and_keeps_no_claim",
        |daemon| async move {
            let elsewhere = daemon.home.join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let mismatched = uuid();
            daemon.store(&mismatched, &elsewhere);
            let mut gone = daemon.agent("cwd-missing", &uuid());
            gone.cwd = daemon.home.join("deleted").to_string_lossy().into_owned();
            let mut uninstalled = daemon.agent("not-installed", &uuid());
            uninstalled.agent_type = Some("crush".into());
            let mut account = daemon.agent("account", &uuid());
            account.account_id = Some("gone".into());
            let mut unsupported = daemon.agent("unsupported", &uuid());
            unsupported.agent_type = Some("pi".into());
            let mut exhausted = daemon.agent("exhausted", &uuid());
            exhausted.attempts = 2;
            exhausted.last_attempt_at_ms = Some(u64::MAX);
            exhausted.processes = vec![PaneProcess {
                pid: u32::MAX,
                start_time: Some(1),
            }];
            daemon
                .seed(vec![
                    daemon.agent("conversation", &uuid()),
                    daemon.agent("mismatch", &mismatched),
                    gone,
                    uninstalled,
                    account,
                    unsupported,
                    exhausted,
                ])
                .await;
            daemon.plan().await;
            daemon.restore().await;

            for (pane, state, reason) in [
                (
                    "conversation",
                    PaneContinuityState::Interrupted,
                    REASON_CONVERSATION_MISSING,
                ),
                (
                    "mismatch",
                    PaneContinuityState::Interrupted,
                    REASON_CWD_MISMATCH,
                ),
                (
                    "cwd-missing",
                    PaneContinuityState::Interrupted,
                    REASON_CWD_MISSING,
                ),
                (
                    "not-installed",
                    PaneContinuityState::Interrupted,
                    REASON_AGENT_NOT_INSTALLED,
                ),
                (
                    "account",
                    PaneContinuityState::Interrupted,
                    REASON_ACCOUNT_MISSING,
                ),
                (
                    "unsupported",
                    PaneContinuityState::Interrupted,
                    REASON_AGENT_NOT_RESUMABLE,
                ),
                (
                    "exhausted",
                    PaneContinuityState::Failed,
                    REASON_ATTEMPTS_EXHAUSTED,
                ),
            ] {
                let record = daemon.current(pane);
                assert_eq!(record.state, PaneState::NotRunning, "{pane}");
                assert_eq!(record.kind, PaneKind::Agent, "{pane}");
                assert_eq!(record.continuity.state, state, "{pane}");
                assert_eq!(record.continuity.reason.as_deref(), Some(reason), "{pane}");
            }
            assert!(daemon.service.terminal_service.list_sessions().is_empty());
            assert!(daemon.launches().is_empty());
            assert_eq!(daemon.service.spawn_claims.in_flight(), 0);
            assert_eq!(daemon.service.provider_claim_len_for_test(), 0);
        },
    );
}

#[test]
fn retrying_an_agent_pane_resumes_its_conversation() {
    isolated(
        "resume::retrying_an_agent_pane_resumes_its_conversation",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let mut failed = daemon.agent("lost", &id);
            failed.state = PaneState::NotRunning;
            failed.continuity.state = PaneContinuityState::Failed;
            failed.attempts = 2;
            daemon.seed(vec![failed]).await;

            daemon.service.retry_pane_restore("lost").await.unwrap();

            let record = daemon.current("lost");
            assert_eq!(record.state, PaneState::Running);
            assert_eq!(record.kind, PaneKind::Agent);
            assert_eq!(record.continuity.state, PaneContinuityState::Restored);
            assert_eq!(record.attempts, 1);
            daemon.ready(&record.session_id).await;
            assert!(daemon.launches()[0].contains(&id));
            daemon.close_all().await;
        },
    );
}

#[test]
fn an_agent_lost_in_two_crashes_fails_while_others_return() {
    isolated(
        "resume::an_agent_lost_in_two_crashes_fails_while_others_return",
        |mut daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let bad = daemon.agent("bad", &id);
            daemon.seed(vec![bad]).await;
            for attempt in 1..=2 {
                daemon.lose("bad").await;
                daemon.plan().await;
                daemon.restore().await;
                let bad = daemon.current("bad");
                assert_eq!((bad.state, bad.attempts), (PaneState::Running, attempt));
                daemon = daemon.crash().await;
            }
            daemon.lose("bad").await;
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let good = daemon.agent("good", &id);
            daemon.seed(vec![good]).await;
            daemon.lose("good").await;

            daemon.plan().await;
            daemon.restore().await;

            let bad = daemon.current("bad");
            assert_eq!(bad.state, PaneState::NotRunning);
            assert_eq!(bad.continuity.state, PaneContinuityState::Failed);
            assert_eq!(daemon.current("good").state, PaneState::Running);
            daemon.close_all().await;
        },
    );
}
