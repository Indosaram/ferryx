//! The life of pane records. Every wait is on the recorder's change signal, never on timing.
use ferryx_daemon::daemon::pane_continuity::records::{
    awaits_exit, client_view, endable, mark_awaiting_exit, AgentSighting, BareShells,
    PaneObservation, SpawnedPane, ENDED_RECORD_RETENTION_MS, MAX_ENDED_RECORDS, QUIT_CONFIRM,
};
use ferryx_daemon::daemon::pane_continuity::store::{
    PaneContinuity, PaneContinuityStore, PaneProcess, PaneRecord, PaneState, PaneTab,
    PANE_RECORDS_FILE_NAME,
};
use ferryx_daemon::daemon::protocol::PaneContinuityState;
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::{DaemonSessionService, SpawnOptions};
use ferryx_daemon_client::remote::machine_protocol::SharedTab;
use std::{sync::Arc, time::Duration};

const BOUND: Duration = Duration::from_secs(30);

struct Daemon {
    service: Arc<DaemonSessionService>,
    _server: DaemonServer,
    root: tempfile::TempDir,
    _repo: tempfile::TempDir,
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
        let server = DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        server
            .handle_register_workspace("ws", repo.path().to_str().unwrap())
            .unwrap();
        Self {
            service: server.session_service.clone(),
            _server: server,
            root,
            _repo: repo,
        }
    }

    /// The record a daemon starting now would read.
    fn on_disk(&self, session_id: &str) -> Option<PaneRecord> {
        PaneContinuityStore::load(self.root.path())
            .records()
            .records
            .get(session_id)
            .cloned()
    }

    async fn seed(&self, record: PaneRecord) {
        let Ok(()) = self
            .service
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(record.session_id.clone(), record);
                Ok::<_, std::convert::Infallible>(())
            })
            .await
            .unwrap();
    }

    /// Makes every records write fail: a file cannot be renamed over a directory.
    fn block_writes(&self) {
        let path = self.root.path().join(PANE_RECORDS_FILE_NAME);
        if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::create_dir(&path).unwrap();
    }

    fn unblock_writes(&self) {
        std::fs::remove_dir(self.root.path().join(PANE_RECORDS_FILE_NAME)).unwrap();
    }

    async fn committed(
        &self,
        session_id: &str,
        wanted: impl Fn(&PaneRecord) -> bool,
    ) -> PaneRecord {
        let mut changed = self.service.pane_records.subscribe();
        tokio::time::timeout(BOUND, async {
            loop {
                let records = self.service.pane_continuity.records();
                if let Some(record) = records.records.get(session_id).filter(|r| wanted(r)) {
                    return record.clone();
                }
                changed.changed().await.expect("the recorder is alive");
            }
        })
        .await
        .expect("the record was committed")
    }
}

fn pane(session_id: &str) -> PaneRecord {
    SpawnedPane {
        session_id,
        workspace_id: "ws",
        worktree: None,
        cwd: "/work".into(),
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

#[tokio::test]
async fn exit_code_unknown_is_recorded_as_exited() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    daemon
        .service
        .pane_records
        .process_ended("p", None, false)
        .await;
    let record = daemon.on_disk("p").unwrap();
    assert_eq!((record.state, record.exit_code), (PaneState::Exited, None));
}

#[tokio::test]
async fn exit_during_stopping_changes_nothing() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    daemon.service.pane_records.mark_stopping().await;
    daemon
        .service
        .pane_records
        .process_ended("p", Some(1), false)
        .await;
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Running);
    let store = PaneContinuityStore::load(daemon.root.path());
    assert!(store.records().header.stopping);
    assert!(store.records().header.stopping_at_ms.is_some());
}

#[tokio::test]
async fn an_exit_that_beats_the_running_write_is_not_lost() {
    let daemon = Daemon::new();
    daemon.service.pane_records.stage(pane("p"));
    daemon
        .service
        .pane_records
        .process_ended("p", Some(3), false)
        .await;
    daemon.service.pane_records.flush_blocking().unwrap();
    let record = daemon.on_disk("p").unwrap();
    assert_eq!(
        (record.state, record.exit_code),
        (PaneState::Exited, Some(3))
    );
}

#[tokio::test]
async fn a_close_whose_process_survives_returns_the_record_to_running() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    let ticket = daemon
        .service
        .pane_records
        .begin("p", PaneState::Closing)
        .await
        .unwrap();
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Closing);
    daemon.service.pane_records.settle(ticket, true).await;
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Running);
}

#[tokio::test]
async fn an_exit_during_a_close_that_fails_is_recorded() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    let recorder = &daemon.service.pane_records;
    let ticket = recorder.begin("p", PaneState::Closing).await.unwrap();
    recorder.process_ended("p", Some(3), false).await;
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Closing);
    recorder.settle(ticket, true).await;
    let record = daemon.on_disk("p").unwrap();
    assert_eq!(
        (record.state, record.exit_code),
        (PaneState::Exited, Some(3))
    );
}

#[tokio::test]
async fn an_exit_during_a_close_that_succeeds_ends_closed() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    let recorder = &daemon.service.pane_records;
    let ticket = recorder.begin("p", PaneState::Closing).await.unwrap();
    recorder.process_ended("p", Some(3), false).await;
    recorder.settle(ticket, false).await;
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Closed);
}

#[tokio::test]
async fn a_begin_whose_write_fails_leaves_no_transition_behind() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    let recorder = &daemon.service.pane_records;
    daemon.block_writes();
    assert!(recorder.begin("p", PaneState::Closing).await.is_err());
    daemon.unblock_writes();

    let ticket = recorder.begin("p", PaneState::Closing).await.unwrap();
    recorder.process_ended("p", Some(3), false).await;
    recorder.settle(ticket, true).await;
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Exited);

    // A registration left over would hand that exit to the next transition of this id.
    daemon.seed(pane("p")).await;
    let ticket = recorder.begin("p", PaneState::Closing).await.unwrap();
    recorder.settle(ticket, true).await;
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Running);
}

#[tokio::test]
async fn overlapping_closes_end_closed_when_one_of_them_succeeds() {
    let daemon = Daemon::new();
    let recorder = &daemon.service.pane_records;
    for (id, first_fails) in [("failed-first", true), ("succeeded-first", false)] {
        daemon.seed(pane(id)).await;
        let first = recorder.begin(id, PaneState::Closing).await.unwrap();
        let second = recorder.begin(id, PaneState::Closing).await.unwrap();
        if first_fails {
            recorder.settle(first, true).await;
            recorder.settle(second, false).await;
        } else {
            recorder.settle(second, false).await;
            recorder.settle(first, true).await;
        }
        assert_eq!(daemon.on_disk(id).unwrap().state, PaneState::Closed, "{id}");
    }
}

#[tokio::test]
async fn an_exit_during_a_hibernation_that_succeeds_stays_hibernated() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    let recorder = &daemon.service.pane_records;
    let ticket = recorder.begin("p", PaneState::Hibernated).await.unwrap();
    recorder.process_ended("p", Some(3), false).await;
    // A successful hibernation never settles its ticket.
    drop(ticket);
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Hibernated);
}

#[tokio::test]
async fn close_on_failed_interrupted_and_restoring_panes_records_closed() {
    let daemon = Daemon::new();
    let cases = [
        ("failed", PaneState::NotRunning, PaneContinuityState::Failed),
        (
            "interrupted",
            PaneState::NotRunning,
            PaneContinuityState::Interrupted,
        ),
        (
            "restoring",
            PaneState::Restoring,
            PaneContinuityState::Restoring,
        ),
    ];
    for (id, state, continuity) in cases {
        let mut record = pane(id);
        record.state = state;
        record.continuity = PaneContinuity {
            state: continuity,
            reason: None,
        };
        daemon.seed(record).await;
        daemon.service.handle_close(id).await.unwrap();
        assert_eq!(daemon.on_disk(id).unwrap().state, PaneState::Closed, "{id}");
    }
}

#[tokio::test]
async fn close_on_a_replaced_id_closes_the_replacement_and_cancels_its_restore() {
    let daemon = Daemon::new();
    let mut old = pane("old");
    old.state = PaneState::NotRunning;
    old.replacement_id = Some("new".into());
    daemon.seed(old).await;
    let mut new = pane("new");
    new.state = PaneState::Restoring;
    new.recovered_from = Some("old".into());
    daemon.seed(new).await;

    daemon.service.handle_close("old").await.unwrap();

    assert_eq!(daemon.on_disk("old").unwrap().state, PaneState::Closed);
    assert_eq!(daemon.on_disk("new").unwrap().state, PaneState::Closed);
    assert!(daemon.service.pane_records.restore_cancelled("old"));
}

#[tokio::test]
async fn closing_an_exited_pane_keeps_its_exit_time() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    daemon
        .service
        .pane_records
        .process_ended("p", Some(0), false)
        .await;
    let exited_at = daemon.on_disk("p").unwrap().updated_at_ms;
    daemon.service.handle_close("p").await.unwrap();
    let record = daemon.on_disk("p").unwrap();
    assert_eq!(record.state, PaneState::Closed);
    assert_eq!(
        (record.updated_at_ms, record.exit_code),
        (exited_at, Some(0))
    );
}

#[tokio::test]
async fn ended_records_past_retention_are_dropped_by_the_next_write() {
    let daemon = Daemon::new();
    let mut stale = pane("stale");
    stale.state = PaneState::Closed;
    stale.updated_at_ms -= ENDED_RECORD_RETENTION_MS + 1;
    daemon.seed(stale).await;
    daemon.service.pane_records.stage(pane("p"));
    daemon.service.pane_records.flush_blocking().unwrap();
    assert_eq!(daemon.on_disk("stale"), None);
    assert!(daemon.on_disk("p").is_some());
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn wm_endsession_writes_the_stopping_marker() {
    use ferryx_daemon::daemon::session_end::{shutdown_handler, start_session_end_window};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_ENDSESSION};
    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let handler = shutdown_handler(server, tokio::runtime::Handle::current());
    let window = start_session_end_window(handler).unwrap();
    let sent = tokio::task::spawn_blocking(move || {
        // SAFETY: the window lives as long as this process.
        unsafe { SendMessageW(window as _, WM_ENDSESSION, 1, 0) };
    });
    tokio::time::timeout(BOUND, sent).await.unwrap().unwrap();
    let store = PaneContinuityStore::load(root.path());
    assert!(store.records().header.stopping);
}

fn seen(session_id: &str, cwd: &str) -> PaneObservation {
    PaneObservation {
        session_id: session_id.into(),
        cwd: Some(cwd.into()),
        size: None,
        agent: AgentSighting::Unknown,
        provider_session: None,
        agent_process: None,
    }
}

#[tokio::test]
async fn an_exit_during_a_handover_that_fails_is_written_when_writes_reopen() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    daemon.service.pane_continuity.set_writes_closed(true);
    daemon
        .service
        .pane_records
        .process_ended("p", Some(3), false)
        .await;
    // While closed, and so for good after a committed handover, nothing is written.
    assert_eq!(daemon.on_disk("p").unwrap().state, PaneState::Running);
    daemon.service.pane_continuity.set_writes_closed(false);
    let record = daemon
        .committed("p", |record| record.state == PaneState::Exited)
        .await;
    assert_eq!(record.exit_code, Some(3));
}

#[tokio::test]
async fn failed_writes_report_the_error_and_queue_no_waiter() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    daemon.block_writes();
    for cwd in ["/one", "/two", "/three"] {
        let written = daemon
            .service
            .pane_records
            .observe(vec![seen("p", cwd)])
            .await;
        assert!(written.is_err());
    }
    assert_eq!(daemon.service.pane_records.retry_waiters(), 0);
    daemon.unblock_writes();
    daemon.committed("p", |record| record.cwd == "/three").await;
}

#[tokio::test]
async fn an_agent_process_is_recorded_once_beside_the_shell() {
    let daemon = Daemon::new();
    let shell = PaneProcess {
        pid: 10,
        start_time: Some(1),
    };
    let mut record = pane("p");
    record.processes = vec![shell.clone()];
    daemon.seed(record).await;
    let mut observation = seen("p", "/work");
    for pid in [20, 30] {
        let agent = PaneProcess {
            pid,
            start_time: Some(2),
        };
        observation.agent_process = Some(agent.clone());
        daemon
            .service
            .pane_records
            .observe(vec![observation.clone()])
            .await
            .unwrap();
        assert_eq!(
            daemon.on_disk("p").unwrap().processes,
            vec![shell.clone(), agent]
        );
    }
    let before = daemon.on_disk("p").unwrap().updated_at_ms;
    daemon
        .service
        .pane_records
        .observe(vec![observation])
        .await
        .unwrap();
    assert_eq!(daemon.on_disk("p").unwrap().updated_at_ms, before);
}

#[tokio::test]
async fn ended_records_are_capped_oldest_first() {
    let daemon = Daemon::new();
    let template = pane("ended");
    let Ok(()) = daemon
        .service
        .pane_continuity
        .update_records(move |file| {
            for index in 0..MAX_ENDED_RECORDS + 5 {
                let mut record = template.clone();
                record.session_id = format!("ended-{index:05}");
                record.state = PaneState::Closed;
                record.updated_at_ms -= (MAX_ENDED_RECORDS + 5 - index) as u64;
                file.records.insert(record.session_id.clone(), record);
            }
            Ok::<_, std::convert::Infallible>(())
        })
        .await
        .unwrap();
    daemon.service.pane_records.stage(pane("p"));
    daemon.service.pane_records.flush_blocking().unwrap();
    let records = daemon.service.pane_continuity.records();
    assert_eq!(records.records.len(), MAX_ENDED_RECORDS + 1);
    assert!(!records.records.contains_key("ended-00004"));
    assert!(records.records.contains_key("ended-00005"));
}

fn options() -> SpawnOptions {
    SpawnOptions {
        worktree: None,
        cwd: None,
        cols: 80,
        rows: 24,
        shell: None,
    }
}

async fn spawn(daemon: &Daemon) -> String {
    daemon
        .service
        .handle_spawn(&uuid::Uuid::new_v4().to_string(), "ws", options(), None)
        .await
        .unwrap()
}

fn leaf(session_id: &str) -> serde_json::Value {
    serde_json::json!({ "type": "leaf", "leafId": session_id, "backendSessionId": session_id })
}

fn split(first: &str, second: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "split", "direction": "horizontal", "ratio": 0.5,
        "first": leaf(first), "second": leaf(second),
    })
}

fn tab(id: &str, pinned: bool, tree: serde_json::Value) -> SharedTab {
    serde_json::from_value(serde_json::json!({
        "id": id, "kind": "terminal", "label": id, "pinned": pinned, "paneTree": tree,
    }))
    .unwrap()
}

async fn close_from_phone(
    daemon: &Daemon,
    id: &str,
    epoch: u64,
    remove_panes: bool,
) -> Result<(), String> {
    daemon
        .service
        .close_machine(ferryx_daemon::daemon::session_service::MachineClose {
            device: "phone",
            request: &uuid::Uuid::new_v4().to_string(),
            digest: "close",
            id,
            expected_epoch: ferryx_foundation::scoped_contracts::Epoch(epoch),
            remove_panes,
            check: Arc::new(|| Ok(())),
        })
        .await
}

#[tokio::test]
async fn a_failed_close_with_remove_panes_keeps_every_leaf_and_the_process() {
    let daemon = Daemon::new();
    let mut command =
        portable_pty::CommandBuilder::new(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" });
    if cfg!(unix) {
        command.args(["-c", "exec sleep 60"]);
    }
    let service = &daemon.service;
    service.set_test_shell_command(command);
    let shared = spawn(&daemon).await;
    let tabs = vec![
        tab("split", false, split(&shared, "other")),
        tab("pinned", true, leaf(&shared)),
    ];
    service
        .put_layout_for("ws", None, 0, tabs.clone())
        .await
        .unwrap();
    let parked = vec![tab("parked", false, leaf(&shared))];
    service
        .put_layout_for("ws", Some("wt:feature"), 0, parked.clone())
        .await
        .unwrap();
    let layouts = || {
        (
            service.layout_for("ws", None),
            service.layout_for("ws", Some("wt:feature")),
        )
    };
    let before = layouts();
    assert_eq!((&before.0.tabs, &before.1.tabs), (&tabs, &parked));

    daemon.block_writes();
    let refused = close_from_phone(&daemon, &shared, service.epoch, true).await;
    assert_eq!(refused.unwrap_err(), "OPERATION_OUTCOME_UNKNOWN");
    // Tabs, leaves and revision of both documents.
    assert_eq!(layouts(), before);
    assert!(service.session_is_live(&shared));
    assert_eq!(
        service.pane_records.get(&shared).unwrap().state,
        PaneState::Running
    );

    // Only the failure kept them: the same close goes through once records can be written.
    daemon.unblock_writes();
    close_from_phone(&daemon, &shared, service.epoch, true)
        .await
        .unwrap();
    assert!(!service.session_is_live(&shared));
    let (main, parked) = layouts();
    assert_eq!(main.tabs, [tab("split", false, leaf("other"))]);
    assert!(parked.tabs.is_empty());
}

#[cfg(unix)]
mod spawned {
    use super::*;
    use crate::test_support::LayoutNews;
    use ferryx_daemon::daemon::agent_state::AgentState;
    use ferryx_daemon::daemon::pane_continuity::records::{RestoreSpawn, TAB_GRACE_MS};
    use ferryx_daemon::daemon::pane_continuity::store::PaneKind;
    use ferryx_daemon::daemon::protocol::DaemonResponse;
    use ferryx_daemon::daemon::protocol::{
        AgentProviderSession, AgentProviderSessionKey, AgentStateOrigin,
    };
    use ferryx_daemon::daemon::session_service::{SpawnRequestFingerprint, StoredSessionMeta};
    use ferryx_daemon::remote::machine_protocol::SessionOpener;
    use ferryx_daemon_client::remote::machine_protocol::SharedPane;
    use ferryx_foundation::scoped_contracts::Epoch;

    fn daemon_running(script: &str) -> Daemon {
        let daemon = Daemon::new();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", script]);
        daemon.service.set_test_shell_command(command);
        daemon
    }

    fn publish(daemon: &Daemon, session_id: &str, conversation: &str) {
        daemon
            .service
            .agent_state_hub()
            .publish_canonical(AgentState {
                session_id: session_id.into(),
                state: "idle".into(),
                agent: Some("claude".into()),
                provider_session: Some(AgentProviderSession {
                    launcher: None,
                    key: AgentProviderSessionKey::SessionId,
                    id: conversation.into(),
                    transcript_path: None,
                }),
                detail: None,
                origin: AgentStateOrigin::Agent,
                outcome: None,
                kind: None,
            });
    }

    #[tokio::test]
    async fn spawn_writes_a_running_record_before_the_id_is_returned() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let record = daemon.on_disk(&id).expect("recorded");
        assert_eq!(record.state, PaneState::Running);
        assert_eq!(record.kind, PaneKind::Shell);
        assert_eq!(record.workspace_id, "ws");
        assert_eq!(record.processes.len(), 1);
        daemon.service.handle_close(&id).await.unwrap();
    }

    fn tab_showing(session_id: &str) -> SharedTab {
        SharedTab {
            content: None,
            id: "tab".into(),
            kind: "terminal".into(),
            label: "tab".into(),
            pinned: false,
            custom_label: None,
            unpinned: false,
            pane_tree: Some(SharedPane::leaf("leaf", session_id)),
        }
    }

    /// Where the listed row of `session_id` still needs a tab, and whether it is a worker's.
    async fn tab_of(daemon: &Daemon, session_id: &str) -> (Option<String>, bool) {
        let rows = daemon
            .service
            .machine_sessions_routed(Epoch(1))
            .await
            .unwrap();
        let row = rows
            .sessions
            .into_iter()
            .find(|row| row.target.session_id == session_id)
            .expect("a listed pane");
        let continuity = row.continuity.expect("continuity");
        (continuity.awaits_tab_in, continuity.background)
    }

    #[tokio::test]
    async fn a_pane_awaits_a_tab_until_a_layout_names_it() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        assert_eq!(tab_of(&daemon, &id).await, (Some("ws".into()), false));
        assert_eq!(
            daemon.on_disk(&id).unwrap().tab,
            Some(PaneTab::Awaited),
            "a daemon started next must know it too"
        );

        // Nobody is shown the tabs of the workspace-level document.
        let put = daemon.service.put_layout("ws", 0, vec![tab_showing(&id)]);
        put.await.unwrap();
        assert_eq!(tab_of(&daemon, &id).await, (Some("ws".into()), false));

        let put = |revision, tabs| {
            let service = &daemon.service;
            service.put_layout_for("ws", Some("main"), revision, tabs)
        };
        put(0, vec![tab_showing(&id)]).await.unwrap();
        assert_eq!(tab_of(&daemon, &id).await, (None, false));
        // It may be on its way to another document, so it does not wait again at once.
        put(1, vec![]).await.unwrap();
        assert_eq!(tab_of(&daemon, &id).await, (None, false));
        assert_eq!(daemon.on_disk(&id).unwrap().tab, None);
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_supervisors_pane_awaits_no_tab() {
        let daemon = daemon_running("exec sleep 60");
        let id = daemon
            .service
            .handle_spawn("hub-1-worker", "ws", options(), None)
            .await
            .unwrap();
        // D-A: a supervisor's pane is recorded as Background (never awaits a tab) and is omitted
        // from listings meant for people.
        let rows = daemon
            .service
            .machine_sessions_routed(Epoch(1))
            .await
            .unwrap();
        assert!(
            rows.sessions.iter().all(|row| row.target.session_id != id),
            "supervisor pane must stay hidden from machine_sessions_routed"
        );
        assert_eq!(daemon.on_disk(&id).unwrap().tab, Some(PaneTab::Background));
        assert!(!daemon.service.shown_to_people(&id));
        daemon.service.handle_close(&id).await.unwrap();

        // A lane on this machine that a supervisor elsewhere asked for, and a person's pane in a
        // worktree that only sounds like one.
        let recorder = &daemon.service.pane_records;
        for (id, opener, tab) in [
            ("lane", Some(SessionOpener::Supervisor), PaneTab::Background),
            ("person", None, PaneTab::Awaited),
        ] {
            let mut record = pane(id);
            record.worktree = Some(ferryx_worktree::WorktreeIdentity {
                ws_id: "ws".into(),
                slug: "lane-7".into(),
            });
            recorder.stage_spawned(record, opener);
            assert_eq!(recorder.get(id).unwrap().tab, Some(tab), "{id}");
        }
        assert_eq!(
            recorder.opener_below(Some("lane")),
            SessionOpener::Supervisor,
            "a worker's own agent is a worker"
        );
        assert_eq!(recorder.opener_below(Some("person")), SessionOpener::Viewer);

        // A pane from before the marker was kept says nothing, also once it is restored.
        daemon.seed(pane("older")).await;
        recorder.stage_spawned(pane("older"), None);
        assert_eq!(recorder.get("older").unwrap().tab, None);
    }

    /// The sessions the main checkout's document names, once it has `revision`.
    async fn placed(daemon: &Daemon, revision: u64) -> Vec<String> {
        let layout = tokio::time::timeout(
            BOUND,
            daemon
                .service
                .wait_layout_for("ws", Some("main"), revision - 1, BOUND),
        )
        .await
        .expect("the pane is placed");
        assert_eq!(layout.revision, revision);
        let tabs = serde_json::to_value(&layout.tabs).unwrap();
        tabs.as_array()
            .unwrap()
            .iter()
            .map(|tab| {
                let id = tab["paneTree"]["backendSessionId"].as_str().unwrap();
                assert_eq!(tab["id"], format!("tab:owner-{id}"));
                id.to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_pane_no_desktop_opened_gets_one_tab_while_no_window_shows_its_worktree() {
        let daemon = daemon_running("exec sleep 60");
        let mut news = LayoutNews::of(&daemon.service);
        let mut opened = Vec::new();
        for (revision, request) in [(1, "mcp-first"), (2, "mcp-second")] {
            let spawned = daemon
                .service
                .handle_spawn(request, "ws", options(), None)
                .await;
            opened.push(spawned.unwrap());
            assert_eq!(placed(&daemon, revision).await, opened, "{request}");
        }

        // Asked for again, also after a restart of the daemon, it stays the one tab.
        let service = &daemon.service;
        service.place_awaited_pane(&opened[0]).await;
        assert_eq!(service.layout_for("ws", Some("main")).revision, 2);

        // A tab a person closed does not come back.
        close_from_phone(&daemon, &opened[0], service.epoch, true)
            .await
            .unwrap();
        service.place_awaited_pane(&opened[0]).await;
        assert_eq!(placed(&daemon, 3).await, opened[1..]);

        // Every change is announced to phones and windows, whichever device made it.
        assert_eq!(
            news.heard(service).await,
            [1, 2, 3].map(|revision| LayoutNews::change("ws", Some("main"), revision))
        );
        service.handle_close(&opened[1]).await.unwrap();
    }

    #[tokio::test]
    async fn a_new_pane_is_announced_and_says_whether_a_desktop_is_about_to_show_it() {
        let daemon = daemon_running("exec sleep 60");
        let mut desktop = daemon.service.remote_event_tx.subscribe();
        for (request, unclaimed, announced) in [
            ("a-desktops", false, 1),
            ("mcp-tool", true, 1),
            ("hub-1-worker", false, 0),
        ] {
            let spawned = daemon
                .service
                .handle_spawn(request, "ws", options(), None)
                .await;
            let id = spawned.unwrap();
            let heard = std::iter::from_fn(|| desktop.try_recv().ok())
                .filter(|event| {
                    event.event == "local_panes_changed"
                        && event.payload["sessionId"] == id.as_str()
                })
                .count();
            assert_eq!(heard, announced, "{request}");
            let row = daemon.service.pane_continuity_of(&id).unwrap();
            // One that no desktop opened gets its tab from the daemon, maybe already.
            if !unclaimed {
                assert!(!row.unclaimed, "{request}");
                assert_eq!(row.awaits_tab_in.is_some(), announced == 1, "{request}");
            }
            daemon.service.handle_close(&id).await.unwrap();
        }

        // What a phone says of itself stays with the pane.
        let recorder = &daemon.service.pane_records;
        recorder.stage_spawned(pane("phone"), Some(SessionOpener::Viewer));
        let row = |id: &str| daemon.service.pane_continuity_of(id).unwrap();
        assert!(row("phone").unclaimed);
        recorder.stage_spawned(pane("phone"), None);
        assert!(row("phone").unclaimed, "a restore keeps it");

        // The desktop that opened a pane died before it named it: after its time any may show it.
        recorder.stage_spawned(pane("orphan"), None);
        assert!(!row("orphan").unclaimed);
        let mut record = recorder.get("orphan").unwrap();
        record.awaited_since_ms = record.awaited_since_ms.map(|since| since - TAB_GRACE_MS);
        recorder.stage(record);
        assert!(row("orphan").unclaimed);
        recorder.stage_spawned(pane("orphan"), None);
        assert!(
            row("orphan").unclaimed,
            "a restore does not start its time again"
        );
        let mut ahead = recorder.get("orphan").unwrap();
        ahead.awaited_since_ms = Some(u64::MAX);
        recorder.stage(ahead);
        assert!(row("orphan").unclaimed, "the clock was set back");
    }

    #[tokio::test]
    async fn a_reported_conversation_is_recorded_and_the_agent_quitting_leaves_a_shell() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;

        publish(&daemon, &id, "conversation-1");
        daemon.service.sync_pane_records().await;
        let record = daemon.on_disk(&id).unwrap();
        assert_eq!(record.kind, PaneKind::Agent);
        assert_eq!(record.agent_type.as_deref(), Some("claude"));
        assert_eq!(
            record.provider_session.map(|provider| provider.id),
            Some("conversation-1".into())
        );

        daemon.service.agent_state_hub().release_foreground(&id);
        daemon.service.sync_pane_records().await;
        let record = daemon.on_disk(&id).unwrap();
        assert_eq!(record.kind, PaneKind::Shell);
        assert!(record.agent_ended_at_ms.is_some());
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn exit_code_zero_is_recorded() {
        let daemon = daemon_running("exit 0");
        let id = spawn(&daemon).await;
        let record = daemon
            .committed(&id, |record| record.state == PaneState::Exited)
            .await;
        assert_eq!(record.exit_code, Some(0));
    }

    #[tokio::test]
    async fn exit_code_non_zero_is_recorded() {
        let daemon = daemon_running("exit 3");
        let id = spawn(&daemon).await;
        let record = daemon
            .committed(&id, |record| record.state == PaneState::Exited)
            .await;
        assert_eq!(record.exit_code, Some(3));
    }

    #[tokio::test]
    async fn a_relinquished_pty_records_nothing() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let manager = daemon.service.terminal_service.pty_manager();
        let pid = manager.get_session(&id).unwrap().pid().unwrap();
        // As in a handover: the export pauses the reader, which the relinquish then releases.
        let export = manager.export_session_off_runtime(&id).await.unwrap();
        let mut changed = daemon.service.pane_records.subscribe();
        manager.relinquish_transferred_session(&id).await.unwrap();
        tokio::time::timeout(BOUND, changed.changed())
            .await
            .expect("the lifecycle watcher ran")
            .unwrap();
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Running);
        // SAFETY: signals only the child this test spawned.
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        drop(export);
    }

    #[tokio::test]
    async fn hibernate_is_recorded_and_the_exit_it_causes_is_not() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        daemon.service.handle_hibernate(&id).await.unwrap();
        daemon
            .service
            .pane_records
            .process_ended(&id, Some(1), false)
            .await;
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Hibernated);
    }

    #[tokio::test]
    async fn close_records_closed_before_it_returns() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        daemon.service.handle_close(&id).await.unwrap();
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Closed);
    }

    #[tokio::test]
    async fn a_failed_close_does_not_leave_the_record_closed() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        daemon.block_writes();
        assert!(daemon.service.handle_close(&id).await.is_err());
        assert_eq!(
            daemon.service.pane_records.get(&id).unwrap().state,
            PaneState::Running
        );
        assert!(daemon.service.session_is_live(&id));
        daemon.unblock_writes();
        daemon.service.handle_close(&id).await.unwrap();
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Closed);
    }

    /// Ends a child that ignores the gentle signals when its test fails before closing it.
    struct KillOnDrop(i32);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            // SAFETY: signals only the child the test spawned.
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
            }
        }
    }

    #[tokio::test]
    async fn a_kill_failure_on_close_returns_the_record_to_running() {
        use crate::daemon::session_service::machine_tests::{fixture, target};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_root, owner, request) = fixture().await;
        let service = owner.session_service.clone();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "trap '' HUP INT TERM; echo ready; exec sleep 60"]);
        service.set_test_shell_command(command);
        let issued = target();
        let id = service
            .spawn_machine(
                request,
                "device".into(),
                "digest".into(),
                issued.clone(),
                std::time::Instant::now() + Duration::from_secs(10),
                Arc::new(|| Ok(())),
            )
            .await
            .unwrap();
        let (history, mut output) = service
            .terminal_service
            .output_hub()
            .subscribe(&id)
            .unwrap();
        let mut seen = history;
        tokio::time::timeout(BOUND, async {
            while !seen.windows(5).any(|window| window == b"ready") {
                seen.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        })
        .await
        .expect("the trap is installed");
        let pid = service
            .terminal_service
            .get_session(&id)
            .unwrap()
            .pid()
            .unwrap() as i32;
        let leftover = KillOnDrop(pid);
        // Calls: entry, journal intent, before the close, the PTY manager's entry, then the one
        // right before the kill, reached only because the child ignores the gentle signals.
        let calls = AtomicUsize::new(0);
        let closed = service
            .close_machine(ferryx_daemon::daemon::session_service::MachineClose {
                device: "device",
                request: "close",
                digest: "close",
                id: &id,
                expected_epoch: issued.daemon_epoch,
                remove_panes: false,
                check: Arc::new(move || match calls.fetch_add(1, Ordering::SeqCst) {
                    0..=3 => Ok(()),
                    _ => Err("kill refused".into()),
                }),
            })
            .await;
        assert_eq!(closed.unwrap_err(), "OPERATION_OUTCOME_UNKNOWN");
        // SAFETY: signal 0 only asks whether the child this test spawned exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the child survived");
        assert!(service.session_is_live(&id));
        assert_eq!(
            service.pane_records.get(&id).unwrap().state,
            PaneState::Running
        );
        // The retry ends the child and records the close.
        service.handle_close(&id).await.unwrap();
        // SAFETY: as above.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the child is gone");
        std::mem::forget(leftover);
        assert!(!service.session_is_live(&id));
        assert_eq!(
            service.pane_records.get(&id).unwrap().state,
            PaneState::Closed
        );
    }

    #[tokio::test]
    async fn a_pane_adopted_from_a_keeper_is_recorded_and_watched() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        // A keeper pane has a PTY here but neither metadata nor a record.
        daemon.service.session_metadata.write().remove(&id);
        let key = id.clone();
        let Ok(()) = daemon
            .service
            .pane_continuity
            .update_records(move |file| {
                file.records.remove(&key);
                Ok::<_, std::convert::Infallible>(())
            })
            .await
            .unwrap();
        let (output, ended) = tokio::sync::watch::channel(());
        daemon
            .service
            .record_adopted_panes(vec![(id.clone(), ended)])
            .await;
        let record = daemon.on_disk(&id).expect("keeper pane recorded");
        assert_eq!(
            (record.workspace_id.as_str(), record.state),
            ("ws", PaneState::Running)
        );
        drop(output);
        daemon
            .committed(&id, |record| record.state == PaneState::Exited)
            .await;
        daemon
            .service
            .terminal_service
            .close_session(&id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ownerless_shell_adopted_in_handover_gets_no_record_tab_or_metadata() {
        use ferryx_daemon::daemon::protocol::{DaemonSessionDetails, DaemonSessionDetailsParams};
        use ferryx_daemon::daemon::server::transferred_ownership::adopt_transferred_ownership;

        let predecessor = daemon_running("exec sleep 60");
        let id = spawn(&predecessor).await;
        let export = predecessor
            .service
            .terminal_service
            .pty_manager()
            .export_session_off_runtime(&id)
            .await
            .expect("export the live PTY");
        let (master, mut snapshot) = export.into_parts();
        // A gateway-spawned shell has no worktree_path, while its live process cwd is inside the
        // project root.
        snapshot.worktree_path = None;

        let successor = Daemon::new();
        successor
            ._server
            .handle_register_workspace("project", predecessor._repo.path().to_str().unwrap())
            .unwrap();
        let mut declared = DaemonSessionDetails::new(DaemonSessionDetailsParams {
            session_id: id.clone(),
            workspace_id: None,
            worktree: None,
            cwd: Some(predecessor._repo.path().to_string_lossy().into_owned()),
            cols: snapshot.cols,
            rows: snapshot.rows,
            running: true,
            start_sequence: None,
            end_sequence: None,
            last_output_age_ms: None,
            suspended: false,
        });
        declared.incarnation = snapshot.incarnation.clone();
        adopt_transferred_ownership(&successor.service.session_metadata, &id, &declared, None)
            .expect("ownerless shell is adopted without metadata");

        let adopter = successor.service.terminal_service.pty_manager();
        adopter
            .expect_transferred_owner(snapshot.clone())
            .expect("predecessor identity");
        let output = adopter
            .adopt_transferred_session(master, snapshot)
            .expect("successor adopts the PTY");
        let _ = successor
            .service
            .terminal_service
            .pump_adopted_output(id.clone(), output);
        predecessor
            .service
            .terminal_service
            .pty_manager()
            .relinquish_transferred_session(&id)
            .await
            .expect("predecessor relinquishes");

        successor
            .service
            .record_adopted_panes_for_handover(
                successor.service.terminal_service.take_adopted_ends(),
                &std::collections::HashSet::new(),
            )
            .await;

        assert_eq!(successor.on_disk(&id), None, "no pane record on disk");
        assert_eq!(
            successor.service.pane_records.get(&id),
            None,
            "no pane record in memory"
        );
        assert!(
            successor.service.layout("project").tabs.is_empty(),
            "no tab added to the project layout"
        );

        let listed = successor
            .service
            .machine_sessions_routed(Epoch(successor._server.epoch()))
            .await
            .unwrap();
        assert!(
            listed.sessions.iter().all(|s| s.target.session_id != id),
            "ownerless shell is not listed under the project"
        );
        assert!(
            !successor.service.session_metadata.read().contains_key(&id),
            "reconcile does not attach metadata to the ownerless shell"
        );

        // A session really adopted from the retired keeper during a handover still gets recorded.
        let (_output, ended) = tokio::sync::watch::channel(());
        successor
            .service
            .record_adopted_panes_for_handover(
                vec![(id.clone(), ended)],
                &std::collections::HashSet::from([id.clone()]),
            )
            .await;
        let keeper_record = successor
            .on_disk(&id)
            .expect("retired keeper session is still recorded");
        assert_eq!(
            (keeper_record.workspace_id.as_str(), keeper_record.state),
            ("project", PaneState::Running)
        );

        successor
            .service
            .terminal_service
            .close_session(&id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_saved_shell_pane_is_owned_and_an_unsaved_one_is_not() {
        let daemon = daemon_running("exec sleep 60");
        let saved = spawn(&daemon).await;
        daemon.block_writes();
        let unsaved = spawn(&daemon).await;
        let mut rows = Vec::new();
        for id in [&saved, &unsaved] {
            let response = daemon._server.describe_session_identity(id).await;
            let ferryx_daemon::daemon::protocol::DaemonResponse::DescribeSessionOk {
                session, ..
            } = response
            else {
                panic!("{id} is described");
            };
            rows.push(session.continuity.expect("a recorded pane"));
        }
        assert!(rows[0].owned && !rows[1].owned);
        assert_eq!(rows[1].reason.as_deref(), Some("notSaved"));
        daemon.unblock_writes();
    }

    /// Holds the records writer until the returned sender is used or dropped.
    fn hold_writer(daemon: &Daemon) -> std::sync::mpsc::Sender<()> {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (held, is_held) = std::sync::mpsc::channel();
        let store = Arc::clone(&daemon.service.pane_continuity);
        std::thread::spawn(move || {
            let _ = store.update_records_blocking(|_| {
                held.send(()).unwrap();
                let _ = wait.recv();
                Err::<(), ()>(())
            });
        });
        is_held.recv().unwrap();
        release
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_duplicate_spawn_gets_no_id_before_the_record_is_written() {
        let daemon = daemon_running("exec sleep 60");
        let release = hold_writer(&daemon);
        let request = uuid::Uuid::new_v4().to_string();
        let start = || {
            let (service, request) = (daemon.service.clone(), request.clone());
            tokio::spawn(async move {
                service
                    .handle_spawn(&request, "ws", options(), None)
                    .await
                    .unwrap()
            })
        };
        let first = start();
        tokio::time::timeout(BOUND, async {
            while daemon
                .service
                .session_metadata
                .read()
                .sessions_for_request(&request)
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first spawn published its pane");
        let second = start();
        tokio::time::timeout(BOUND, async {
            while !second.is_finished() && daemon.service.spawn_claims.waiters() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the duplicate either waits or returns");
        assert!(!second.is_finished() && !first.is_finished());
        release.send(()).unwrap();
        let first = first.await.unwrap();
        assert_eq!(second.await.unwrap(), first);
        assert!(daemon.on_disk(&first).is_some());
        daemon.service.handle_close(&first).await.unwrap();
    }

    /// Polls `close` once, then drops it, as a disconnecting client does.
    async fn abandon<F: std::future::Future>(close: F) {
        tokio::select! {
            biased;
            _ = close => panic!("the writer is held"),
            _ = std::future::ready(()) => {}
        }
    }

    #[tokio::test]
    async fn an_abandoned_close_still_completes() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let release = hold_writer(&daemon);
        abandon(daemon.service.handle_close(&id)).await;
        release.send(()).unwrap();
        daemon
            .committed(&id, |record| record.state == PaneState::Closed)
            .await;
    }

    #[tokio::test]
    async fn an_abandoned_machine_close_still_completes() {
        use crate::daemon::session_service::machine_tests::{fixture, target};
        let (_root, owner, request) = fixture().await;
        let service = owner.session_service.clone();
        let issued = target();
        let id = service
            .spawn_machine(
                request,
                "device".into(),
                "digest".into(),
                issued.clone(),
                std::time::Instant::now() + Duration::from_secs(10),
                Arc::new(|| Ok(())),
            )
            .await
            .unwrap();
        let mut changed = service.pane_records.subscribe();
        abandon(
            service.close_machine(ferryx_daemon::daemon::session_service::MachineClose {
                device: "device",
                request: "abandoned",
                digest: "abandoned",
                id: &id,
                expected_epoch: issued.daemon_epoch,
                remove_panes: false,
                check: Arc::new(|| Ok(())),
            }),
        )
        .await;
        tokio::time::timeout(BOUND, async {
            while service.pane_records.get(&id).unwrap().state != PaneState::Closed {
                changed.changed().await.unwrap();
            }
        })
        .await
        .expect("the close finished");
    }

    #[tokio::test]
    async fn a_resize_and_a_cd_are_written_by_the_next_sync_only() {
        let daemon = daemon_running("cd /; printf ready; exec sleep 60");
        let id = spawn(&daemon).await;
        let (mut seen, mut output) = daemon
            .service
            .terminal_service
            .output_hub()
            .subscribe(&id)
            .unwrap();
        tokio::time::timeout(BOUND, async {
            while !seen.windows(5).any(|window| window == b"ready") {
                seen.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        })
        .await
        .expect("the shell changed directory");
        daemon.service.resize_session(&id, 100, 30).await.unwrap();
        // Coalesced: nothing is written until a sync pass runs.
        let record = daemon.on_disk(&id).unwrap();
        assert_eq!((record.cols, record.rows), (80, 24));
        daemon.service.sync_pane_records().await;
        let record = daemon.on_disk(&id).unwrap();
        assert_eq!((record.cols, record.rows), (100, 30));
        let pid = daemon
            .service
            .terminal_service
            .get_session(&id)
            .unwrap()
            .pid()
            .unwrap();
        assert_eq!(
            ferryx_foundation::util::process_cwd(pid).unwrap(),
            std::path::Path::new("/")
        );
        assert_eq!(record.cwd, "/");
        // A pass that finds nothing new wakes nobody who follows the records.
        let changed = daemon.service.pane_records.subscribe();
        daemon.service.sync_pane_records().await;
        assert!(!changed.has_changed().unwrap());
        daemon.service.handle_close(&id).await.unwrap();
    }

    /// Starts the record sync and waits for the pass it begins with.
    async fn start_sync(daemon: &Daemon) -> tokio::sync::watch::Receiver<(usize, usize)> {
        let mut passes = daemon.service.pane_records.sync_passes();
        daemon.service.spawn_pane_record_sync();
        tokio::time::timeout(BOUND, passes.wait_for(|(_, ended)| *ended == 1))
            .await
            .expect("the first pass ended")
            .unwrap();
        passes
    }

    #[tokio::test]
    async fn idle_panes_cost_no_sync_pass_and_a_resize_costs_one() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let passes = start_sync(&daemon).await;

        tokio::time::pause();
        for _ in 0..50 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(*passes.borrow(), (1, 1), "the panes did nothing");
        daemon.service.resize_session(&id, 100, 30).await.unwrap();
        daemon
            .committed(&id, |record| (record.cols, record.rows) == (100, 30))
            .await;
        // Counted as a pass begins, so one that ran before the resize would show here. Time is
        // still paused, so the settling pass cannot have begun however slow the machine is.
        assert_eq!(passes.borrow().0, 2);
        tokio::time::resume();
        let record = daemon.on_disk(&id).unwrap();
        assert_eq!((record.cols, record.rows), (100, 30));
        daemon.service.handle_close(&id).await.unwrap();
    }

    // The next three wait less than the fallback pass takes, so the signal alone must record them.
    #[tokio::test]
    async fn a_directory_change_is_recorded_after_output() {
        let daemon = daemon_running("read _; cd /; printf moved; exec sleep 60");
        let id = spawn(&daemon).await;
        start_sync(&daemon).await;
        assert_ne!(daemon.on_disk(&id).unwrap().cwd, "/");
        daemon
            .service
            .terminal_service
            .write_input(&id, b"go\n")
            .unwrap();
        daemon.committed(&id, |record| record.cwd == "/").await;
        assert_eq!(daemon.on_disk(&id).unwrap().cwd, "/");
        daemon.service.handle_close(&id).await.unwrap();
    }

    /// A phone's keys reach the pane through the router, not through a daemon request.
    #[tokio::test]
    async fn a_directory_change_after_silent_input_from_a_phone_is_recorded() {
        use crate::remote::backend::RemoteSessionBackend as _;
        let daemon = daemon_running("stty -echo; printf ready; read _; cd /; exec sleep 60");
        let id = spawn(&daemon).await;
        let (mut seen, mut output) = daemon
            .service
            .terminal_service
            .output_hub()
            .subscribe(&id)
            .unwrap();
        tokio::time::timeout(BOUND, async {
            while !seen.windows(5).any(|window| window == b"ready") {
                seen.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        })
        .await
        .expect("the shell stopped echoing");
        start_sync(&daemon).await;
        assert_ne!(daemon.on_disk(&id).unwrap().cwd, "/");
        daemon
            .service
            .router()
            .write_input(&id, b"go\n")
            .await
            .unwrap();
        daemon.committed(&id, |record| record.cwd == "/").await;
        assert_eq!(daemon.on_disk(&id).unwrap().cwd, "/");
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn an_agent_report_is_recorded_without_any_output() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        start_sync(&daemon).await;
        publish(&daemon, &id, "conversation-1");
        let record = daemon
            .committed(&id, |record| record.provider_session.is_some())
            .await;
        assert_eq!(record.kind, PaneKind::Agent);
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn an_adopted_ssh_pane_is_not_recorded() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        daemon
            .service
            .session_metadata
            .write()
            .get_mut(&id)
            .unwrap()
            .workspace_id = "ssh:host:project".into();
        let key = id.clone();
        let Ok(()) = daemon
            .service
            .pane_continuity
            .update_records(move |file| {
                file.records.remove(&key);
                Ok::<_, std::convert::Infallible>(())
            })
            .await
            .unwrap();
        let (_output, ended) = tokio::sync::watch::channel(());
        daemon
            .service
            .record_adopted_panes(vec![(id.clone(), ended)])
            .await;
        assert_eq!(daemon.on_disk(&id), None);
        daemon
            .service
            .terminal_service
            .close_session(&id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn graceful_shutdown_marks_stopping_before_a_pty_ends() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        daemon._server.shutdown_gracefully("test").await;
        let store = PaneContinuityStore::load(daemon.root.path());
        assert!(store.records().header.stopping);
        daemon
            .service
            .terminal_service
            .close_session(&id)
            .await
            .unwrap();
        daemon
            .service
            .pane_records
            .process_ended(&id, Some(0), false)
            .await;
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Running);
    }

    #[tokio::test]
    async fn the_store_files_hold_no_environment_arguments_or_output() {
        let daemon = Daemon::new();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "printf 'out-%s\n' marker; read _", "argument-marker"]);
        command.env("FERRYX_TEST_SECRET", "environment-marker");
        daemon.service.set_test_shell_command(command);
        let id = spawn(&daemon).await;
        let (mut seen, mut output) = daemon
            .service
            .terminal_service
            .output_hub()
            .subscribe(&id)
            .unwrap();
        tokio::time::timeout(BOUND, async {
            while !String::from_utf8_lossy(&seen).contains("out-marker") {
                seen.extend_from_slice(&output.recv().await.unwrap().bytes);
            }
        })
        .await
        .expect("the program printed");
        daemon.service.sync_pane_records().await;

        assert!(daemon.on_disk(&id).is_some());
        for entry in std::fs::read_dir(daemon.root.path()).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.starts_with("pane-") {
                continue;
            }
            let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
            for marker in ["argument-marker", "environment-marker", "out-marker"] {
                assert!(!text.contains(marker), "{name} holds {marker}");
            }
        }
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_pane_whose_process_ends_by_itself_keeps_its_layout_place() {
        let daemon = daemon_running("read _; exit 0");
        let id = spawn(&daemon).await;
        daemon
            .service
            .put_layout(
                "ws",
                0,
                vec![tab(
                    "t",
                    false,
                    serde_json::json!({ "type": "leaf", "leafId": id, "backendSessionId": id }),
                )],
            )
            .await
            .unwrap();
        let before = daemon.service.layout("ws");

        daemon
            .service
            .terminal_service
            .write_input_operation(&id, 0, b"\n".to_vec())
            .unwrap()
            .await
            .unwrap();
        daemon
            .committed(&id, |record| record.state == PaneState::Exited)
            .await;

        assert_eq!(daemon.service.layout("ws"), before);
    }

    #[tokio::test]
    async fn a_document_that_lacks_a_pane_closes_nothing() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let leaf = serde_json::json!({ "type": "leaf", "leafId": id, "backendSessionId": id });
        let first = daemon
            .service
            .put_layout("ws", 0, vec![tab("t", false, leaf)])
            .await
            .unwrap();

        daemon
            .service
            .put_layout("ws", first.revision, Vec::new())
            .await
            .unwrap();

        assert!(daemon.service.session_is_live(&id));
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Running);
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn shared_session_close_ends_a_desktop_pane_and_every_leaf() {
        let daemon = daemon_running("exec sleep 60");
        let shared = spawn(&daemon).await;
        let other = spawn(&daemon).await;
        let tabs = vec![
            tab("split", false, split(&shared, &other)),
            tab("alone", false, leaf(&shared)),
            tab("pinned", true, split(&shared, &other)),
        ];
        let service = &daemon.service;
        service
            .put_layout_for("ws", None, 0, tabs.clone())
            .await
            .unwrap();
        service
            .put_layout_for(
                "ws",
                Some("wt:feature"),
                0,
                vec![tab("parked", false, leaf(&shared))],
            )
            .await
            .unwrap();

        let mut news = LayoutNews::of(service);
        news.heard(service).await;
        close_from_phone(&daemon, &shared, service.epoch, true)
            .await
            .unwrap();
        assert_eq!(
            news.heard(service).await,
            [
                LayoutNews::change("ws", None, 2),
                LayoutNews::change("ws", Some("wt:feature"), 2),
            ]
        );

        assert!(!service.terminal_service.list_sessions().contains(&shared));
        let survivors = vec![
            tab("split", false, leaf(&other)),
            tab("pinned", true, leaf(&other)),
        ];
        let main = service.layout_for("ws", None);
        assert_eq!((main.revision, main.tabs), (2, survivors.clone()));
        assert!(service.layout_for("ws", Some("wt:feature")).tabs.is_empty());
        // A client that had not seen the close publishes its old tree.
        let late = service.put_layout_for("ws", None, 2, tabs).await.unwrap();
        assert_eq!(late.tabs, survivors);
        service.handle_close(&other).await.unwrap();
    }

    #[tokio::test]
    async fn shared_session_close_bare_or_with_a_bad_epoch_is_refused() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let epoch = daemon.service.epoch;
        for bad in [0, epoch + 1] {
            let refused = close_from_phone(&daemon, &id, bad, true).await;
            assert_eq!(refused.unwrap_err(), "STALE_EPOCH");
        }
        let bare = close_from_phone(&daemon, &id, epoch, false).await;
        assert_eq!(bare.unwrap_err(), "SESSION_NOT_FOUND");
        assert!(daemon
            .service
            .terminal_service
            .list_sessions()
            .contains(&id));
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn shared_session_close_removes_a_pane_with_no_process() {
        let daemon = Daemon::new();
        daemon.seed(pane("gone")).await;
        daemon
            .service
            .put_layout_for("ws", None, 0, vec![tab("t", false, leaf("gone"))])
            .await
            .unwrap();
        close_from_phone(&daemon, "gone", daemon.service.epoch, true)
            .await
            .unwrap();
        assert_eq!(daemon.on_disk("gone").unwrap().state, PaneState::Closed);
        assert!(daemon.service.layout_for("ws", None).tabs.is_empty());
    }

    #[tokio::test]
    async fn shared_session_close_ends_a_pane_that_is_only_a_record_or_a_leaf() {
        let daemon = Daemon::new();
        for (id, state, continuity) in [
            (
                "restoring",
                PaneState::Restoring,
                PaneContinuityState::Restoring,
            ),
            ("failed", PaneState::NotRunning, PaneContinuityState::Failed),
        ] {
            let mut record = pane(id);
            record.state = state;
            record.continuity.state = continuity;
            daemon.seed(record).await;
        }
        let tabs = ["restoring", "failed", "leaf-only"]
            .map(|id| tab(id, false, leaf(id)))
            .to_vec();
        daemon
            .service
            .put_layout_for("ws", None, 0, tabs)
            .await
            .unwrap();
        for id in ["restoring", "failed", "leaf-only"] {
            close_from_phone(&daemon, id, daemon.service.epoch, false)
                .await
                .unwrap();
        }
        for id in ["restoring", "failed"] {
            assert_eq!(daemon.on_disk(id).unwrap().state, PaneState::Closed);
        }
        assert!(daemon.service.layout_for("ws", None).tabs.is_empty());
    }

    #[tokio::test]
    async fn shared_session_close_retries_a_layout_write_that_failed() {
        let daemon = Daemon::new();
        let put = daemon
            .service
            .put_layout_for("ws", None, 0, vec![tab("t", false, leaf("gone"))])
            .await
            .unwrap();
        let layouts = daemon.root.path().join("pane-layouts.v1.json");
        std::fs::remove_file(&layouts).unwrap();
        std::fs::create_dir(&layouts).unwrap();
        daemon.service.remove_panes_of(vec!["gone".into()]).await;
        assert_eq!(daemon.service.layout_for("ws", None).revision, put.revision);
        std::fs::remove_dir(&layouts).unwrap();
        let layout = daemon
            .service
            .wait_layout_for("ws", None, put.revision, BOUND)
            .await;
        assert!(layout.tabs.is_empty());
    }

    #[tokio::test]
    async fn workspace_close_records_live_and_processless_panes_closed() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let mut failed = pane("failed");
        failed.state = PaneState::NotRunning;
        daemon.seed(failed).await;
        daemon
            .service
            .handle_close_workspace_sessions("ws")
            .await
            .unwrap();
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Closed);
        assert_eq!(daemon.on_disk("failed").unwrap().state, PaneState::Closed);
    }

    #[tokio::test]
    async fn adoption_records_a_pane_and_repeated_adoption_keeps_its_mark() {
        let daemon = daemon_running("exec sleep 60");
        let id = spawn(&daemon).await;
        let key = id.clone();
        let Ok(()) = daemon
            .service
            .pane_continuity
            .update_records(move |file| {
                file.records.remove(&key);
                Ok::<_, std::convert::Infallible>(())
            })
            .await
            .unwrap();

        let (first, ended) = tokio::sync::watch::channel(());
        daemon
            .service
            .record_adopted_panes(vec![(id.clone(), ended)])
            .await;
        let mut record = daemon.on_disk(&id).expect("adopted pane recorded");
        assert_eq!(record.state, PaneState::Running);

        record.continuity = PaneContinuity {
            state: PaneContinuityState::Interrupted,
            reason: Some("olderVersionRan".into()),
        };
        daemon.seed(record.clone()).await;
        let (_second, ended) = tokio::sync::watch::channel(());
        daemon
            .service
            .record_adopted_panes(vec![(id.clone(), ended)])
            .await;
        assert_eq!(daemon.on_disk(&id).unwrap().continuity, record.continuity);

        // The first adoption's output ending is an exit with no known code.
        drop(first);
        let exited = daemon
            .committed(&id, |record| record.state == PaneState::Exited)
            .await;
        assert_eq!(exited.exit_code, None);
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_user_spawn_that_cannot_be_saved_stays_open_and_is_saved_later() {
        let daemon = daemon_running("exec sleep 60");
        daemon.block_writes();
        let mut machine = daemon.service.workspace_service.machine_events.subscribe();
        let mut desktop = daemon.service.remote_event_tx.subscribe();
        let id = spawn(&daemon).await;
        assert!(daemon.service.session_is_live(&id));
        assert!(daemon.service.session_metadata.read()[&id].continuity_not_saved);
        let mut announced = || {
            let machine = std::iter::from_fn(|| machine.try_recv().ok())
                .filter(|event| {
                    event["type"] == "inventoryInvalidated" && event["sessionId"] == id.as_str()
                })
                .count();
            let desktop = std::iter::from_fn(|| desktop.try_recv().ok())
                .filter(|event| {
                    event.event == "local_panes_changed"
                        && event.payload["sessionId"] == id.as_str()
                })
                .count();
            (machine, desktop)
        };
        assert_eq!(announced(), (1, 1), "the reason appeared");

        let mut changed = daemon.service.pane_records.subscribe();
        daemon.unblock_writes();
        tokio::time::timeout(BOUND, async {
            while daemon.service.session_metadata.read()[&id].continuity_not_saved {
                changed.changed().await.unwrap();
            }
        })
        .await
        .expect("the write is retried");
        assert_eq!(daemon.on_disk(&id).unwrap().state, PaneState::Running);
        // The retry task clears the flag and announces it without yielding in between.
        assert_eq!(announced(), (1, 1), "the reason cleared");
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_live_ssh_pane_says_that_it_is_not_saved() {
        let daemon = Daemon::new();
        let descriptor: ferryx_daemon::terminal::remote::RemoteSessionDescriptor =
            serde_json::from_value(serde_json::json!({
                "backendSessionId": "ssh-pane",
                "target": {"hostId": "h", "ownerId": "o", "epoch": "1", "backendSessionId": "t"},
                "config": {
                    "host": {"id": "h", "label": "h", "hostname": "127.0.0.1", "port": 22,
                             "source": "manual", "authMethod": "agent"},
                    "environment": {"platform": "posix", "executor": "sh", "version": "1",
                                    "home": "/tmp", "temp": "/tmp", "git": true},
                    "helper": {"executable": "/bin/true", "root": "/tmp"},
                    "projectId": "ssh:1",
                    "projectPath": "/tmp",
                    "worktree": null,
                    "agentIdentity": null
                },
                "clientRequestId": "req-ssh",
                "remoteCursor": "0",
                "cols": 80,
                "rows": 24
            }))
            .unwrap();
        daemon
            .service
            .terminal_service
            .remote()
            .restore(descriptor)
            .unwrap();
        daemon.seed(pane("ssh-pane")).await;
        daemon.service.session_metadata.write().insert(
            "ssh-pane".into(),
            StoredSessionMeta {
                lineage: None,
                spawned_agent: None,
                continuity_not_saved: true,
                client_request_id: "req-ssh".into(),
                machine_session: None,
                workspace_id: "ssh:1".into(),
                worktree: None,
                cwd: "/tmp".into(),
                provider_claim: None,
                spawn_fingerprint: SpawnRequestFingerprint {
                    workspace_id: "ssh:1".into(),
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

        let DaemonResponse::DescribeSessionOk { session, .. } =
            daemon.service.handle_describe_session("ssh-pane")
        else {
            panic!("the SSH pane is described");
        };
        let rows = daemon
            .service
            .machine_sessions_routed(Epoch(1))
            .await
            .unwrap()
            .sessions;
        let row = rows
            .iter()
            .find(|row| row.target.session_id == "ssh-pane")
            .expect("the SSH pane is listed");

        for continuity in [session.continuity, row.continuity.clone()] {
            assert_eq!(continuity.unwrap().reason.as_deref(), Some("notSaved"));
        }
    }

    fn restore() -> RestoreSpawn {
        RestoreSpawn {
            session_id: uuid::Uuid::new_v4().to_string(),
            recovered_from: "lost".into(),
            attempts: 1,
            continuity: PaneContinuity {
                state: PaneContinuityState::Restored,
                reason: None,
            },
            notice: None,
            preloaded_scrollback: None,
            account_id: None,
        }
    }

    #[tokio::test]
    async fn a_restore_spawn_records_its_attempt_count() {
        let daemon = daemon_running("exec sleep 60");
        let id = daemon
            .service
            .handle_restore_spawn(restore(), "restore-request", "ws", options(), None)
            .await
            .unwrap();
        let record = daemon.on_disk(&id).unwrap();
        assert_eq!(record.attempts, 1);
        assert_eq!(record.recovered_from.as_deref(), Some("lost"));
        assert!(record.last_attempt_at_ms.is_some());
        daemon.service.handle_close(&id).await.unwrap();
    }

    #[tokio::test]
    async fn a_restore_spawn_that_cannot_be_saved_leaves_no_pty() {
        let daemon = daemon_running("exec sleep 60");
        daemon.block_writes();
        let error = daemon
            .service
            .handle_restore_spawn(restore(), "restore-request", "ws", options(), None)
            .await
            .unwrap_err();
        assert!(error.contains("PANE_RECORD_NOT_SAVED"));
        assert!(daemon.service.terminal_service.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn a_restore_of_a_closed_pane_is_refused() {
        let daemon = daemon_running("exec sleep 60");
        let mut lost = pane("lost");
        lost.state = PaneState::Closed;
        daemon.seed(lost).await;
        let error = daemon
            .service
            .handle_restore_spawn(restore(), "restore-request", "ws", options(), None)
            .await
            .unwrap_err();
        assert!(error.contains("PANE_RESTORE_CANCELLED"));
        assert!(daemon.service.terminal_service.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn restore_spawn_preloads_redacted_scrollback_with_separator_and_close_deletes_snapshot()
    {
        let daemon = daemon_running("exec sleep 60");
        daemon
            .service
            .scrollback_persistence
            .store()
            .save(
                "lost".into(),
                b"prior-line-1\r\nAuthorization: Bearer supersecret_token_987654\r\nKEYFERRYX_SESSION_TOKEN=kfx_secret_12345\r\n"
                    .to_vec(),
            )
            .await
            .unwrap();

        let id = daemon
            .service
            .handle_restore_spawn(restore(), "restore-scrollback", "ws", options(), None)
            .await
            .unwrap();

        let (attachment, _, _) = daemon
            .service
            .terminal_service
            .output_hub()
            .subscribe_with_screen_mirror_for_owner(&id, None, true)
            .expect("attach restored session");
        let replayed = String::from_utf8_lossy(&attachment.snapshot.history);
        assert!(replayed.contains("prior-line-1"), "replayed: {replayed:?}");
        assert!(
            !replayed.contains("supersecret_token_987654")
                && !replayed.contains("kfx_secret_12345"),
            "secrets must be redacted before disk write: {replayed:?}"
        );
        assert!(
            replayed.contains("\r\n\x1b[2m─── Session restored after restart ("),
            "dim restart separator missing: {replayed:?}"
        );

        let screen = daemon
            .service
            .terminal_service
            .output_hub()
            .visible_screen_text(&id)
            .expect("visible screen");
        assert!(screen.text.contains("prior-line-1"));
        assert!(screen.text.contains("─── Session restored after restart ("));

        // Explicit close deletes persisted scrollback for both the active session and its ancestor.
        daemon.service.handle_close(&id).await.unwrap();
        assert_eq!(
            daemon
                .service
                .scrollback_persistence
                .store()
                .load("lost".into())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            daemon
                .service
                .scrollback_persistence
                .store()
                .load(id)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn restore_spawn_skips_scrollback_when_persistence_disabled() {
        let daemon = daemon_running("exec sleep 60");
        daemon
            .service
            .scrollback_persistence
            .store()
            .save("lost".into(), b"should-not-preload\r\n".to_vec())
            .await
            .unwrap();
        daemon
            .service
            .scrollback_persistence
            .setting()
            .set_blocking(false)
            .unwrap();

        let id = daemon
            .service
            .handle_restore_spawn(restore(), "restore-disabled", "ws", options(), None)
            .await
            .unwrap();
        let (attachment, _, _) = daemon
            .service
            .terminal_service
            .output_hub()
            .subscribe_with_screen_mirror_for_owner(&id, None, true)
            .expect("attach restored session");
        let replayed = String::from_utf8_lossy(&attachment.snapshot.history);
        assert!(
            !replayed.contains("should-not-preload"),
            "scrollback must not preload when setting is off: {replayed:?}"
        );
        daemon.service.handle_close(&id).await.unwrap();
    }
}

#[tokio::test]
async fn an_agent_started_again_forgets_the_previous_conversation() {
    let daemon = Daemon::new();
    daemon.seed(pane("p")).await;
    let mut observation = seen("p", "/work");
    observation.agent = AgentSighting::Live("claude".into());
    observation.provider_session = Some(ferryx_daemon::daemon::protocol::AgentProviderSession {
        launcher: None,
        key: ferryx_daemon::daemon::protocol::AgentProviderSessionKey::SessionId,
        id: "first".into(),
        transcript_path: None,
    });
    let records = &daemon.service.pane_records;
    records.observe(vec![observation.clone()]).await.unwrap();
    observation.agent = AgentSighting::Left;
    records.observe(vec![observation.clone()]).await.unwrap();
    assert!(daemon.on_disk("p").unwrap().provider_session.is_some());

    observation.agent = AgentSighting::Live("claude".into());
    observation.provider_session = None;
    records.observe(vec![observation]).await.unwrap();

    assert_eq!(daemon.on_disk("p").unwrap().provider_session, None);
}

#[tokio::test]
async fn a_restored_pane_is_forgiven_when_it_has_lasted_and_not_before() {
    let daemon = Daemon::new();
    let survival = 10 * 60 * 1000;
    let mut restored = pane("p");
    restored.attempts = 1;
    restored.last_attempt_at_ms = Some(1_000);
    daemon.seed(restored).await;
    let records = &daemon.service.pane_records;

    let wait = records.forgive_survivors(1_000 + survival - 5).await;
    assert_eq!(wait, Some(Duration::from_millis(5)));
    assert_eq!(daemon.on_disk("p").unwrap().attempts, 1);

    let wait = records.forgive_survivors(1_000 + survival).await;
    assert_eq!(wait, None);
    assert_eq!(daemon.on_disk("p").unwrap().attempts, 0);
}

#[test]
fn one_bare_listing_does_not_end_an_agent_and_two_apart_do() {
    let mut shells = BareShells::default();
    let start = std::time::Instant::now();
    assert!(!shells.observe("a", true, start));
    assert!(!shells.observe("a", false, start + QUIT_CONFIRM));
    assert!(!shells.observe("a", true, start + QUIT_CONFIRM));
    assert!(shells.observe("a", true, start + QUIT_CONFIRM * 2));
}

#[test]
fn a_close_never_ends_a_process_of_a_live_pane() {
    let own = PaneProcess {
        pid: 1,
        start_time: Some(10),
    };
    let other = PaneProcess {
        pid: 2,
        start_time: Some(20),
    };
    assert_eq!(
        endable(vec![own.clone(), other.clone()], &[other]),
        vec![own]
    );
}

#[test]
fn a_pane_waiting_for_its_processes_is_stored_running_and_read_as_restoring() {
    let mut record: PaneRecord = serde_json::from_value(serde_json::json!({
        "sessionId": "a", "workspaceId": "w", "cwd": "/", "cols": 80, "rows": 24,
        "kind": "agent", "removePanes": false, "clientRequestId": "r", "state": "running",
        "continuity": {"state": "none"}, "attempts": 0, "updatedAtMs": 1
    }))
    .expect("record");
    mark_awaiting_exit(&mut record);
    assert_eq!(record.state, PaneState::Running);
    assert!(awaits_exit(&record));
    let seen = client_view(record);
    assert_eq!(seen.state, PaneState::Restoring);
    assert_eq!(seen.continuity.state, PaneContinuityState::Restoring);
    assert_eq!(seen.continuity.reason, None);
}
