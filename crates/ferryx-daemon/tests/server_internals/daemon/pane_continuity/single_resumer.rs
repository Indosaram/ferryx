//! The daemon alone resumes a lost pane: clients that ask meanwhile get the restored session.
use super::recovery::lost_leader;
use super::resume::{conversation, isolated, uuid, Daemon};
use ferryx_agent_control_proto::AgentControlOp;
use ferryx_daemon::daemon::agent_state::AgentState;
use ferryx_daemon::daemon::pane_continuity::generation::OLDER_VERSION_RAN;
use ferryx_daemon::daemon::pane_continuity::recovery::REASON_PROCESS_SURVIVED;
use ferryx_daemon::daemon::pane_continuity::store::{PaneKind, PaneProcess, PaneRecord, PaneState};
use ferryx_daemon::daemon::protocol::{
    AgentStateOrigin, ContinueMode, DaemonResponse, PaneContinuityState, TerminalStartup,
};
use ferryx_daemon::daemon::server::DaemonServer;
use ferryx_daemon::daemon::session_service::MachineClose;
use ferryx_daemon::daemon::session_service::{SpawnError, SpawnOptions};
use ferryx_daemon::remote::machine_protocol::{
    CreateSessionRequest, RemoteTerminalTarget, SharedPane, SharedTab, Startup,
};
use ferryx_daemon::remote::server::agent_control_service::handle_fenced;
use ferryx_daemon::remote::server::create_remote_router;
use ferryx_daemon::remote::{DeviceAccessScope, DevicePermission};
use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_foundation::util::process_exit::{ExitObservation, ExitWatch};
use std::{
    io::BufRead as _,
    net::SocketAddr,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as SocketError};

const BOUND: Duration = Duration::from_secs(60);

fn resume(id: &str) -> Option<TerminalStartup> {
    Some(TerminalStartup::AgentResume {
        agent_type: "claude".into(),
        provider_session: conversation(id),
        profile: None,
    })
}

fn options(daemon: &Daemon) -> SpawnOptions {
    SpawnOptions {
        worktree: None,
        cwd: Some(daemon.repo.to_string_lossy().into_owned()),
        cols: 80,
        rows: 24,
        shell: None,
    }
}

fn local_resume(
    daemon: &Daemon,
    client: String,
    id: &str,
) -> tokio::task::JoinHandle<Result<String, SpawnError>> {
    let service = Arc::clone(&daemon.service);
    let (options, startup) = (options(daemon), resume(id));
    tokio::spawn(async move { service.handle_spawn(&client, "ws", options, startup).await })
}

#[test]
fn clients_waiting_on_a_restore_get_its_session() {
    isolated(
        "single_resumer::clients_waiting_on_a_restore_get_its_session",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;

            let clients: Vec<_> = (0..7)
                .map(|n| local_resume(&daemon, format!("client-{n}"), &id))
                .collect();
            let request: CreateSessionRequest = serde_json::from_value(serde_json::json!({
                "requestId": uuid(), "workspaceId": "ws", "worktree": null, "cols": 80, "rows": 24,
                "inheritFromSessionId": null, "cwdRelative": null,
                "startup": serde_json::to_value(Startup::AgentResume {
                    agent_type: "claude".into(),
                    provider_session: conversation(&id),
                }).unwrap(),
            }))
            .unwrap();
            let machine = {
                let service = Arc::clone(&daemon.service);
                let target = RemoteTerminalTarget {
                    machine_id: "machine".into(),
                    daemon_epoch: Epoch(1),
                    session_id: uuid(),
                };
                tokio::spawn(async move {
                    service
                        .spawn_machine(
                            request,
                            "device".into(),
                            "digest".into(),
                            target,
                            Instant::now() + BOUND,
                            Arc::new(|| Ok(())),
                        )
                        .await
                })
            };
            // All eight are parked on the planner's claim before the recovery spawn begins.
            while daemon.service.spawn_claims.waiters() < 8 {
                tokio::task::yield_now().await;
            }
            daemon.restore().await;

            let restored = daemon.current("lost").session_id;
            for client in clients {
                match client.await.unwrap() {
                    Err(SpawnError::AgentSessionConflict {
                        existing_session_id,
                        ..
                    }) => assert_eq!(existing_session_id, restored),
                    other => panic!("unexpected answer: {other:?}"),
                }
            }
            assert_eq!(
                machine.await.unwrap().unwrap_err(),
                "AGENT_SESSION_CONFLICT"
            );
            daemon.ready(&restored).await;
            assert_eq!(daemon.launches().len(), 1);
            daemon
                .service
                .handle_spawn("later", "ws", options(&daemon), None)
                .await
                .unwrap();
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_client_can_resume_by_hand_after_a_failed_restore() {
    isolated(
        "single_resumer::a_client_can_resume_by_hand_after_a_failed_restore",
        |daemon| async move {
            let id = uuid();
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;
            // No store record yet, so the restore is refused.
            daemon.restore().await;
            assert_eq!(
                daemon.current("lost").continuity.state,
                PaneContinuityState::Interrupted
            );
            daemon.store(&id, &daemon.repo);

            let session = local_resume(&daemon, "client".into(), &id)
                .await
                .unwrap()
                .unwrap();

            daemon.ready(&session).await;
            assert_eq!(daemon.launches().len(), 1);
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_replaced_id_names_its_replacement_and_processless_panes_stay_listed() {
    isolated(
        "single_resumer::a_replaced_id_names_its_replacement_and_processless_panes_stay_listed",
        |daemon| async move {
            let id = uuid();
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;
            daemon.restore().await;
            let current = daemon.current("lost").session_id;

            match daemon.server.describe_session_identity("lost").await {
                DaemonResponse::Error { code, details, .. } => {
                    assert_eq!(code.as_deref(), Some("SESSION_NOT_FOUND"));
                    assert_eq!(details.unwrap()["replacementSessionId"], current.as_str());
                }
                other => panic!("unexpected answer: {other:?}"),
            }
            assert_eq!(
                daemon
                    .service
                    .machine_detail_routed("lost", Epoch(1))
                    .await
                    .unwrap_err(),
                "SESSION_NOT_FOUND"
            );
            let rows = daemon
                .service
                .machine_sessions_routed(Epoch(1))
                .await
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].target.session_id, current);
            assert!(!rows[0].running);
            let continuity = rows[0].continuity.as_ref().unwrap();
            assert_eq!(continuity.state, PaneContinuityState::Interrupted);
            assert_eq!(continuity.recovered_from.as_deref(), Some("lost"));
        },
    );
}

#[test]
fn a_layout_leaf_without_a_record_is_listed_as_interrupted() {
    isolated(
        "single_resumer::a_layout_leaf_without_a_record_is_listed_as_interrupted",
        |daemon| async move {
            // The layout of a pane whose record never reached the disk.
            let tab = SharedTab {
                id: "tab".into(),
                kind: "terminal".into(),
                label: "tab".into(),
                pinned: false,
                custom_label: None,
                unpinned: false,
                pane_tree: Some(SharedPane::leaf("leaf", "orphan")),
                content: None,
            };
            daemon.service.put_layout("ws", 0, vec![tab]).await.unwrap();
            daemon.plan().await;

            let rows = daemon
                .service
                .machine_sessions_routed(Epoch(1))
                .await
                .unwrap()
                .sessions;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].target.session_id, "orphan");
            assert_eq!(
                rows[0].continuity.as_ref().map(|c| c.state),
                Some(PaneContinuityState::Interrupted)
            );
            assert!(matches!(
                daemon.server.describe_session_identity("orphan").await,
                DaemonResponse::DescribeSessionOk { session, .. } if !session.running
            ));
        },
    );
}

/// The daemon's gateway on a loopback port, with a paired machine-control device.
pub(super) struct Gateway {
    address: SocketAddr,
    token: String,
    _served: tokio::task::JoinSet<()>,
}

/// The gateway's running epoch, and one an earlier daemon generation issued.
pub(super) const EPOCH: u64 = 5;
const OLD_EPOCH: u64 = 2;

impl Gateway {
    pub(super) async fn start(server: &DaemonServer) -> Self {
        let state = Arc::clone(server.remote_state());
        state.daemon_epoch.store(EPOCH, Ordering::SeqCst);
        let pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "client")
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut served = tokio::task::JoinSet::new();
        served.spawn(async move {
            axum::serve(listener, create_remote_router(state))
                .await
                .unwrap();
        });
        Self {
            address,
            token,
            _served: served,
        }
    }

    pub(super) async fn answer(&self, request: reqwest::RequestBuilder) -> (u16, String) {
        let response = request.bearer_auth(&self.token).send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    pub(super) async fn select(&self, workspace_id: &str, session_id: &str) -> (u16, String) {
        let url = format!("http://{}/api/v1/workspace/select", self.address);
        let body = serde_json::json!({ "workspaceId": workspace_id, "sessionId": session_id });
        self.answer(reqwest::Client::new().post(url).json(&body))
            .await
    }

    pub(super) async fn get(&self, path: &str) -> (u16, String) {
        let url = format!("http://{}{path}", self.address);
        self.answer(reqwest::Client::new().get(url)).await
    }

    /// The refusal of a terminal attach: its status and body.
    pub(super) async fn refused_attach(&self, id: &str, epoch: u64, json: bool) -> (u16, String) {
        let mut request = format!(
            "ws://{}/api/v1/terminal/{id}?daemonEpoch={epoch}",
            self.address
        )
        .into_client_request()
        .unwrap();
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.token).parse().unwrap(),
        );
        if json {
            request
                .headers_mut()
                .insert("x-ferryx-refusal-format", "json".parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Err(SocketError::Http(response)) => (
                response.status().as_u16(),
                String::from_utf8(response.body().clone().unwrap_or_default()).unwrap(),
            ),
            other => panic!("the attach must be refused: {other:?}"),
        }
    }
}

#[test]
fn the_gateway_names_the_replacement_of_a_replaced_id() {
    isolated(
        "single_resumer::the_gateway_names_the_replacement_of_a_replaced_id",
        |daemon| async move {
            let id = uuid();
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;
            daemon.restore().await;
            let current = daemon.current("lost").session_id;
            let gateway = Gateway::start(&daemon.server).await;

            for epoch in [EPOCH, OLD_EPOCH] {
                let (status, body) = gateway
                    .get(&format!("/api/v1/sessions/lost?daemonEpoch={epoch}"))
                    .await;
                assert_eq!(status, 404, "{body}");
                let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(body["error"]["code"], "SESSION_NOT_FOUND");
                assert_eq!(
                    body["error"]["details"]["replacementSessionId"],
                    current.as_str()
                );

                let (status, body) = gateway.refused_attach("lost", epoch, true).await;
                assert_eq!(status, 404, "{body}");
                let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(body["code"], "SESSION_NOT_FOUND");
                assert_eq!(body["details"]["replacementSessionId"], current.as_str());

                let (status, body) = gateway.refused_attach("lost", epoch, false).await;
                assert_eq!((status, body.as_str()), (404, "SESSION_NOT_FOUND"));
            }

            // Once the replacement is closed, the old id answers with that end: no list names it.
            tokio::time::timeout(BOUND, daemon.service.handle_close(&current))
                .await
                .expect("close in time")
                .expect("close the replacement");
            // A replacement nothing has heard of is not named either.
            let mut dangling = daemon.agent("dangling", &uuid());
            dangling.state = PaneState::Restoring;
            dangling.replacement_id = Some("never-recorded".into());
            daemon.seed(vec![dangling]).await;
            for (lost, ended) in [("lost", Some("closed")), ("dangling", None)] {
                let (status, body) = gateway
                    .get(&format!("/api/v1/sessions/{lost}?daemonEpoch={EPOCH}"))
                    .await;
                assert_eq!(status, 404, "{body}");
                let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(body["error"]["details"]["paneEnded"].as_str(), ended);
                assert!(
                    body["error"]["details"]["replacementSessionId"].is_null(),
                    "{body}"
                );
            }
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_machine_resume_of_a_live_conversation_names_its_session() {
    isolated(
        "single_resumer::a_machine_resume_of_a_live_conversation_names_its_session",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let live = local_resume(&daemon, "first".into(), &id)
                .await
                .unwrap()
                .unwrap();
            daemon.ready(&live).await;
            let gateway = Gateway::start(&daemon.server).await;

            let request = serde_json::json!({
                "requestId": uuid(), "workspaceId": "ws", "worktree": null,
                "inheritFromSessionId": null, "cwdRelative": null, "cols": 80, "rows": 24,
                "startup": serde_json::to_value(Startup::AgentResume {
                    agent_type: "claude".into(),
                    provider_session: conversation(&id),
                })
                .unwrap(),
            });
            let url = format!("http://{}/api/v1/sessions", gateway.address);
            let (status, body) = gateway
                .answer(reqwest::Client::new().post(url.clone()).json(&request))
                .await;

            assert_eq!(status, 409, "{body}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"]["code"], "AGENT_SESSION_CONFLICT");
            assert_eq!(body["error"]["details"]["existingSessionId"], live.as_str());

            // Once the live one has ended, the same conversation may be named again.
            tokio::time::timeout(BOUND, daemon.service.handle_close(&live))
                .await
                .expect("close in time")
                .expect("close the live pane");
            let mut request = request;
            request["requestId"] = uuid().into();
            let (status, body) = gateway
                .answer(reqwest::Client::new().post(url.clone()).json(&request))
                .await;
            assert!(status < 300, "{status} {body}");
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_pane_waits_while_the_processes_cannot_be_listed() {
    isolated(
        "single_resumer::a_pane_waits_while_the_processes_cannot_be_listed",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let mut lost = daemon.agent("lost", &id);
            // Gone, so that only a listing can tell whether an unrecorded agent still runs.
            lost.processes = vec![PaneProcess {
                pid: i32::MAX as u32,
                start_time: Some(1),
            }];
            daemon.seed(vec![lost]).await;
            let failures = &daemon.service.recovery.listing_failures;

            failures.store(usize::MAX, Ordering::SeqCst);
            daemon.plan().await;
            assert!(daemon.service.recovery.take_next().is_none());
            let waiting = daemon.current("lost");
            assert_eq!(
                (waiting.session_id.as_str(), waiting.state),
                ("lost", PaneState::Running)
            );
            match local_resume(&daemon, "client".into(), &id).await.unwrap() {
                Err(SpawnError::Other(code)) => assert_eq!(code, "MACHINE_SERVICE_UNAVAILABLE"),
                other => panic!("unexpected answer: {other:?}"),
            }

            // One more failure while settling, then listings work: planned without a new start.
            failures.store(1, Ordering::SeqCst);
            let settling = daemon.service.settle_pending_restores();
            tokio::time::timeout(Duration::from_secs(30), settling)
                .await
                .expect("settled in time");
            assert_eq!(failures.load(Ordering::SeqCst), 0);
            assert_eq!(daemon.current("lost").state, PaneState::Restoring);

            // The check right before the spawn fails once as well.
            failures.store(1, Ordering::SeqCst);
            daemon.restore().await;
            assert_eq!(failures.load(Ordering::SeqCst), 0);
            let restored = daemon.current("lost");
            assert_ne!(restored.session_id, "lost");
            assert_eq!(restored.state, PaneState::Running);
            daemon.close_all().await;
        },
    );
}

#[test]
fn agents_waiting_for_a_listing_hold_up_neither_a_shell_nor_a_handover() {
    isolated(
        "single_resumer::agents_waiting_for_a_listing_hold_up_neither_a_shell_nor_a_handover",
        |daemon| async move {
            // One more than are restored at a time, all queued before the shell.
            let agents = ["agent-1", "agent-2", "agent-3", "agent-4"];
            let gone = vec![PaneProcess {
                pid: i32::MAX as u32,
                start_time: Some(1),
            }];
            let mut panes = Vec::new();
            for name in agents {
                let id = uuid();
                daemon.store(&id, &daemon.repo);
                let mut pane = daemon.agent(name, &id);
                pane.processes = gone.clone();
                panes.push(pane);
            }
            let mut shell = daemon.agent("shell", "none");
            shell.kind = PaneKind::Shell;
            shell.agent_type = None;
            shell.provider_session = None;
            shell.processes = gone;
            panes.push(shell);
            daemon.seed(panes).await;
            daemon.plan().await;

            let recovery = &daemon.service.recovery;
            recovery
                .listing_failures
                .store(usize::MAX, Ordering::SeqCst);
            let mut changed = daemon.service.pane_records.subscribe();
            let restoring = tokio::spawn(Arc::clone(&daemon.service).run_pane_restores());
            while daemon.current("shell").state != PaneState::Running {
                changed.changed().await.unwrap();
            }
            let manager = &daemon.server.handover_manager;
            // The legacy socket is bound there.
            std::fs::create_dir_all(std::env::var_os("FERRYX_RUNTIME_DIR").unwrap()).unwrap();
            let _prepared = loop {
                match manager.prepare_handover(&daemon.service.terminal_service) {
                    Ok(prepared) => break prepared,
                    // An attempt may be ending; none is left at a later failed listing.
                    Err(refusal) => {
                        assert!(refusal.starts_with("HANDOVER_BUSY"), "{refusal}");
                        recovery.listing_failed.notified().await;
                    }
                }
            };
            for name in agents {
                let waiting = daemon.current(name);
                assert_eq!((waiting.state, waiting.attempts), (PaneState::Restoring, 0));
            }

            manager.abort_handover().unwrap();
            recovery.listing_failures.store(0, Ordering::SeqCst);
            restoring.await.unwrap();
            for name in agents {
                let restored = daemon.current(name);
                assert_eq!((restored.state, restored.attempts), (PaneState::Running, 1));
            }
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_live_replacement_without_the_claim_does_not_hide_a_survivor() {
    isolated(
        "single_resumer::a_live_replacement_without_the_claim_does_not_hide_a_survivor",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let live = local_resume(&daemon, "first".into(), &id)
                .await
                .unwrap()
                .unwrap();
            let mut old = daemon.agent("old", &id);
            old.state = PaneState::Restoring;
            old.replacement_id = Some(live.clone());
            old.processes = vec![PaneProcess {
                pid: std::process::id(),
                start_time: None,
            }];
            daemon.seed(vec![old]).await;

            match local_resume(&daemon, "claimed".into(), &id).await.unwrap() {
                Err(SpawnError::AgentSessionConflict {
                    existing_session_id,
                    ..
                }) => assert_eq!(existing_session_id, live),
                other => panic!("unexpected answer: {other:?}"),
            }
            daemon.service.provider_session_claims.lock().clear();
            match local_resume(&daemon, "unclaimed".into(), &id)
                .await
                .unwrap()
            {
                Err(SpawnError::AgentSurvived {
                    existing_session_id,
                    ..
                }) => assert_eq!(existing_session_id, "old"),
                other => panic!("unexpected answer: {other:?}"),
            }
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_conversation_whose_agent_survived_is_not_started_again() {
    isolated(
        "single_resumer::a_conversation_whose_agent_survived_is_not_started_again",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let mut survivor = daemon.agent("survivor", &id);
            survivor.processes = vec![PaneProcess {
                pid: std::process::id(),
                start_time: None,
            }];
            *daemon.service.recovery.dying_bound.lock() = Some(Duration::ZERO);
            daemon.seed(vec![survivor, daemon.agent("twin", &id)]).await;
            daemon.plan().await;
            daemon.restore().await;
            assert_eq!(
                daemon.current("twin").continuity.reason.as_deref(),
                Some(REASON_PROCESS_SURVIVED)
            );

            // A client's own resume, whether it names the conversation or continues the latest.
            match local_resume(&daemon, "client".into(), &id).await.unwrap() {
                Err(SpawnError::AgentSurvived {
                    existing_session_id,
                    ..
                }) => assert_eq!(existing_session_id, "survivor"),
                other => panic!("unexpected answer: {other:?}"),
            }
            for (client, startup) in [
                (
                    "continue",
                    TerminalStartup::AgentContinue {
                        agent_type: "claude".into(),
                        provider_session: conversation(&id),
                        mode: ContinueMode::Resume,
                    },
                ),
                (
                    "latest",
                    TerminalStartup::AgentLaunch {
                        command: "claude".into(),
                        args: vec!["--continue".into()],
                        account_id: None,
                        profile: None,
                    },
                ),
            ] {
                let refused = daemon
                    .service
                    .handle_spawn(client, "ws", options(&daemon), Some(startup))
                    .await;
                assert!(
                    matches!(
                        &refused,
                        Err(SpawnError::AgentSurvived { existing_session_id, .. })
                            if existing_session_id == "survivor"
                    ),
                    "{client}: {refused:?}"
                );
            }
            let request: CreateSessionRequest = serde_json::from_value(serde_json::json!({
                "requestId": uuid(), "workspaceId": "ws", "worktree": null, "cols": 80, "rows": 24,
                "inheritFromSessionId": null, "cwdRelative": null,
                "startup": serde_json::to_value(Startup::AgentResume {
                    agent_type: "claude".into(),
                    provider_session: conversation(&id),
                }).unwrap(),
            }))
            .unwrap();
            let target = RemoteTerminalTarget {
                machine_id: "machine".into(),
                daemon_epoch: Epoch(1),
                session_id: uuid(),
            };
            let machine = daemon
                .service
                .spawn_machine(
                    request,
                    "device".into(),
                    "digest".into(),
                    target,
                    Instant::now() + BOUND,
                    Arc::new(|| Ok(())),
                )
                .await;
            assert_eq!(machine.unwrap_err(), "AGENT_SESSION_CONFLICT");

            assert!(daemon.launches().is_empty());
            assert!(daemon.service.terminal_service.list_sessions().is_empty());
            assert_eq!(daemon.service.spawn_claims.in_flight(), 0);
            assert_eq!(daemon.service.provider_claim_len_for_test(), 0);
        },
    );
}

/// The hub supervisor resumes by typing into the pane it watched; it never spawns. While that
/// pane is being restored, its send reaches nothing and starts nothing.
#[test]
fn a_supervisor_resume_during_a_restore_starts_nothing() {
    isolated(
        "single_resumer::a_supervisor_resume_during_a_restore_starts_nothing",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            daemon.seed(vec![daemon.agent("lost", &id)]).await;
            daemon.plan().await;

            let sent = handle_fenced(
                daemon.server.remote_state(),
                AgentControlOp::Send {
                    session_id: "lost".into(),
                    text: "continue".into(),
                    request_id: Some(uuid()),
                    expected_conversation_id: None,
                },
                None,
            )
            .await;
            assert!(matches!(sent, DaemonResponse::Error { .. }), "{sent:?}");
            assert!(daemon.launches().is_empty());

            daemon.restore().await;
            daemon.ready(&daemon.current("lost").session_id).await;
            assert_eq!(daemon.launches().len(), 1);
            daemon.close_all().await;
        },
    );
}

/// A closed agent pane whose process runs until `release` is dropped.
async fn closed_agent_still_exiting(daemon: &Daemon, id: &str) -> std::process::Child {
    daemon.store(id, &daemon.repo);
    let agent = std::process::Command::new("/bin/sh")
        .args(["-c", "read _"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut closed = daemon.agent("closed", id);
    closed.state = PaneState::Closed;
    // The second entry is the pane's recorded agent; its own child is gone.
    closed.processes = vec![
        PaneProcess {
            pid: u32::MAX,
            start_time: Some(1),
        },
        PaneProcess {
            pid: agent.id(),
            start_time: None,
        },
    ];
    daemon.seed(vec![closed]).await;
    agent
}

#[test]
fn a_restart_waits_for_the_closed_agent_to_exit() {
    isolated(
        "single_resumer::a_restart_waits_for_the_closed_agent_to_exit",
        |daemon| async move {
            let id = uuid();
            let mut agent = closed_agent_still_exiting(&daemon, &id).await;
            let (waiting, mut waits) = tokio::sync::mpsc::unbounded_channel();
            *daemon.service.workspace_service.transaction_probe.write() =
                Some(Arc::new(move |stage| {
                    if stage == "sessionAwaitingClosingAgent" {
                        let _ = waiting.send(());
                    }
                }));
            let restart = local_resume(&daemon, "restart".into(), &id);
            tokio::time::timeout(BOUND, waits.recv())
                .await
                .expect("the restart waits for the old agent")
                .unwrap();
            // Nothing else is held up meanwhile.
            tokio::time::timeout(
                BOUND,
                daemon
                    .service
                    .handle_spawn("other", "ws", options(&daemon), None),
            )
            .await
            .expect("another spawn in the workspace is not blocked")
            .unwrap();
            assert!(daemon.launches().is_empty());

            drop(agent.stdin.take());
            let session = tokio::time::timeout(BOUND, restart)
                .await
                .expect("the restart finished")
                .unwrap()
                .unwrap();

            daemon.ready(&session).await;
            assert_eq!(daemon.launches().len(), 1);
            agent.wait().unwrap();
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_restart_is_refused_while_the_closed_agent_keeps_running() {
    isolated(
        "single_resumer::a_restart_is_refused_while_the_closed_agent_keeps_running",
        |daemon| async move {
            let id = uuid();
            let mut agent = closed_agent_still_exiting(&daemon, &id).await;

            let restart = tokio::time::timeout(BOUND, local_resume(&daemon, "restart".into(), &id))
                .await
                .expect("the wait is bounded")
                .unwrap();

            match restart {
                Err(SpawnError::AgentSurvived {
                    existing_session_id,
                    ..
                }) => assert_eq!(existing_session_id, "closed"),
                other => panic!("unexpected answer: {other:?}"),
            }
            assert!(daemon.launches().is_empty());
            agent.kill().unwrap();
            agent.wait().unwrap();
        },
    );
}

/// An interrupted agent pane whose child is gone, with `program` still running in its place.
fn survivor(daemon: &Daemon, id: &str, program: &[&str]) -> (PaneRecord, std::process::Child) {
    let child = std::process::Command::new(program[0])
        .args(&program[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut record = daemon.agent("survivor", id);
    record.state = PaneState::NotRunning;
    record.continuity.state = PaneContinuityState::Interrupted;
    record.continuity.reason = Some(REASON_PROCESS_SURVIVED.into());
    record.processes = vec![PaneProcess {
        pid: child.id(),
        start_time: ferryx_foundation::util::process_start_time(child.id()),
    }];
    (record, child)
}

#[test]
fn a_leftover_shell_does_not_block_a_resume() {
    isolated(
        "single_resumer::a_leftover_shell_does_not_block_a_resume",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let (record, mut shell) =
                survivor(&daemon, &id, &["/bin/sh", "-c", "echo ready; read _"]);
            // macOS's /bin/sh execs the real shell first, and has no readable command meanwhile.
            let output = std::io::BufReader::new(shell.stdout.take().unwrap());
            let _output = said(output.lines(), "ready").await;
            daemon.seed(vec![record]).await;

            let session = local_resume(&daemon, "client".into(), &id)
                .await
                .unwrap()
                .unwrap();

            daemon.ready(&session).await;
            assert_eq!(daemon.launches().len(), 1);
            shell.kill().unwrap();
            shell.wait().unwrap();
            daemon.close_all().await;
        },
    );
}

#[test]
fn an_agent_that_ends_after_the_start_is_resumed_without_a_retry() {
    isolated(
        "single_resumer::an_agent_that_ends_after_the_start_is_resumed_without_a_retry",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let (mut lost, mut agent) = survivor(&daemon, &id, &["/bin/cat"]);
            lost.state = PaneState::Running;
            lost.continuity = Default::default();
            *daemon.service.recovery.dying_bound.lock() = Some(Duration::from_secs(3600));
            daemon.seed(vec![lost]).await;
            daemon.plan().await;
            assert_eq!(daemon.current("survivor").session_id, "survivor");

            // Reaped only after the restore, so it still looks alive to a mere lookup.
            drop(agent.stdin.take());
            tokio::time::timeout(BOUND, daemon.restore())
                .await
                .expect("restored in time");

            let restored = daemon.current("survivor");
            assert_ne!(restored.session_id, "survivor");
            assert_eq!(restored.state, PaneState::Running);
            daemon.ready(&restored.session_id).await;
            assert_eq!(daemon.launches().len(), 1);
            agent.wait().unwrap();
            daemon.close_all().await;
        },
    );
}

#[test]
fn closing_an_interrupted_pane_ends_its_survivor_and_lifts_the_refusal() {
    isolated(
        "single_resumer::closing_an_interrupted_pane_ends_its_survivor_and_lifts_the_refusal",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            // Not a shell, so it cannot be told apart from the agent.
            let (record, mut agent) = survivor(&daemon, &id, &["/bin/cat"]);
            let pid = agent.id();
            daemon.seed(vec![record]).await;
            match local_resume(&daemon, "before".into(), &id).await.unwrap() {
                Err(SpawnError::AgentSurvived { pid: named, .. }) => assert_eq!(named, pid),
                other => panic!("unexpected answer: {other:?}"),
            }
            // Reaped as init would reap an orphan.
            let reaped = tokio::task::spawn_blocking(move || agent.wait().unwrap());

            tokio::time::timeout(BOUND, daemon.service.handle_close("survivor"))
                .await
                .expect("the close finished")
                .unwrap();
            tokio::time::timeout(BOUND, reaped)
                .await
                .expect("the survivor ended")
                .unwrap();
            let session = local_resume(&daemon, "after".into(), &id)
                .await
                .unwrap()
                .unwrap();

            daemon.ready(&session).await;
            assert_eq!(daemon.launches().len(), 1);
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_resume_is_refused_beside_an_agent_no_record_names() {
    isolated(
        "single_resumer::a_resume_is_refused_beside_an_agent_no_record_names",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            // The record holds only the pane's child, which is gone; its agent still runs.
            let (leader, running) = lost_leader(&daemon.repo, Some("claude"));
            let mut record = daemon.agent("survivor", &id);
            record.state = PaneState::NotRunning;
            record.processes = vec![leader.clone()];
            daemon.seed(vec![record]).await;

            let named = match local_resume(&daemon, "client".into(), &id).await.unwrap() {
                Err(SpawnError::AgentSurvived { pid, .. }) => pid,
                other => panic!("unexpected answer: {other:?}"),
            };
            assert_ne!(named, leader.pid);

            let gateway = Gateway::start(&daemon.server).await;
            let request = serde_json::json!({
                "requestId": uuid(), "workspaceId": "ws", "worktree": null,
                "inheritFromSessionId": null, "cwdRelative": null, "cols": 80, "rows": 24,
                "startup": serde_json::to_value(Startup::AgentResume {
                    agent_type: "claude".into(),
                    provider_session: conversation(&id),
                })
                .unwrap(),
            });
            let url = format!("http://{}/api/v1/sessions", gateway.address);
            let (status, body) = gateway
                .answer(reqwest::Client::new().post(url).json(&request))
                .await;
            assert_eq!(status, 409, "{body}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"]["details"]["existingSessionId"], "survivor");
            assert_eq!(body["error"]["details"]["survivorPid"], named);
            assert!(body["error"]["details"]["survivorCommand"]
                .as_str()
                .is_some_and(|command| command.contains("claude")));
            // Retry of the parked pane names the same process, over IPC data and HTTP.
            let refused = daemon
                .service
                .retry_pane_restore("survivor")
                .await
                .expect_err("its agent still runs");
            assert_eq!(refused.code, "PANE_NOT_RESTORABLE");
            assert_eq!(refused.survivor.as_ref().map(|(pid, _)| *pid), Some(named));
            let url = format!(
                "http://{}/api/v1/sessions/survivor/restore",
                gateway.address
            );
            let (status, body) = gateway.answer(reqwest::Client::new().post(url)).await;
            assert_ne!(status, 204, "{body}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"]["code"], "PANE_NOT_RESTORABLE");
            assert_eq!(body["error"]["details"]["survivorPid"], named);
            assert!(body["error"]["details"]["survivorCommand"]
                .as_str()
                .is_some_and(|command| command.contains("claude")));
            assert!(daemon.launches().is_empty());
            drop(running);
        },
    );
}

/// Reads on until the pane printed `marker` `times` times.
async fn printed(daemon: &Daemon, session_id: &str, marker: &str, times: usize) {
    let mut attachment = daemon
        .service
        .terminal_service
        .attach_with_sequence(session_id, None)
        .unwrap();
    let mut bytes = attachment.snapshot.history.clone();
    tokio::time::timeout(BOUND, async {
        while String::from_utf8_lossy(&bytes).matches(marker).count() < times {
            let chunk = attachment.receiver.recv().await.expect("output");
            bytes.extend_from_slice(&chunk.bytes);
        }
    })
    .await
    .expect("the pane printed its marker");
}

#[test]
fn one_listing_serves_a_pass_and_a_new_agent_is_searched_again() {
    isolated(
        "single_resumer::one_listing_serves_a_pass_and_a_new_agent_is_searched_again",
        |daemon| async move {
            // Panes whose shell runs its agent in the shell's own process group.
            let agent = daemon.repo.join("claude");
            std::fs::write(&agent, "echo stub-ready\nread _\n").unwrap();
            let pane = daemon.repo.join("pane.sh");
            std::fs::write(
                &pane,
                "read _; /bin/sh \"$1\"; echo agent-gone; read _; /bin/sh \"$1\"; read _\n",
            )
            .unwrap();
            let mut command = portable_pty::CommandBuilder::new("/bin/sh");
            command.arg(&pane);
            command.arg(&agent);
            daemon.service.set_test_shell_command(command);
            let mut panes = Vec::new();
            for client in ["one", "two"] {
                panes.push(
                    daemon
                        .service
                        .handle_spawn(client, "ws", options(&daemon), None)
                        .await
                        .unwrap(),
                );
            }
            let records = &daemon.service.pane_records;

            daemon.service.sync_pane_records().await;
            assert_eq!(records.listings_taken(), 0, "no pane runs an agent");

            let write = |session_id: &str| {
                daemon
                    .service
                    .terminal_service
                    .write_input(session_id, b"go\n")
                    .unwrap();
            };
            let report = |session_id: &str| {
                daemon.server.agent_states.publish_canonical(AgentState {
                    session_id: session_id.into(),
                    state: "working".into(),
                    agent: Some("claude".into()),
                    provider_session: None,
                    detail: None,
                    origin: AgentStateOrigin::Agent,
                    outcome: None,
                    kind: None,
                });
            };
            for session_id in &panes {
                write(session_id);
                printed(&daemon, session_id, "stub-ready", 1).await;
                report(session_id);
            }
            let agent_of = |session_id: &str| daemon.current(session_id).processes.get(1).cloned();

            daemon.service.sync_pane_records().await;
            assert_eq!(records.listings_taken(), 1);
            let first = agent_of(&panes[0]).expect("the first pane's agent");
            assert!(agent_of(&panes[1]).is_some());

            daemon.service.sync_pane_records().await;
            assert_eq!(records.listings_taken(), 1, "both agents are recorded");

            write(&panes[0]);
            printed(&daemon, &panes[0], "agent-gone", 1).await;
            write(&panes[0]);
            printed(&daemon, &panes[0], "stub-ready", 2).await;
            report(&panes[0]);
            daemon.service.sync_pane_records().await;

            assert_eq!(records.listings_taken(), 2);
            let second = agent_of(&panes[0]).expect("the new agent");
            assert_ne!(second.pid, first.pid);
            daemon.close_all().await;
        },
    );
}

fn close_from_phone(
    daemon: &Daemon,
    epoch: u64,
) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
    let service = daemon.service.clone();
    async move {
        service
            .close_machine(MachineClose {
                device: "phone",
                request: &uuid(),
                digest: "close",
                id: "survivor",
                expected_epoch: Epoch(epoch),
                remove_panes: true,
                check: Arc::new(|| Ok(())),
            })
            .await
    }
}

#[test]
fn a_refused_close_leaves_the_survivor_running() {
    isolated(
        "single_resumer::a_refused_close_leaves_the_survivor_running",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            // Parked because an older version ran; a close still ends what survived.
            let (mut record, mut agent) = survivor(&daemon, &id, &["/bin/cat"]);
            record.continuity.reason = Some(OLDER_VERSION_RAN.into());
            daemon.seed(vec![record]).await;
            let epoch = daemon.service.epoch;

            let refused = close_from_phone(&daemon, epoch + 1).await;
            assert_eq!(refused.unwrap_err(), "STALE_EPOCH");
            assert!(agent.try_wait().unwrap().is_none());

            // Reaped as init would reap an orphan.
            let reaped = tokio::task::spawn_blocking(move || agent.wait().unwrap());
            tokio::time::timeout(BOUND, close_from_phone(&daemon, epoch))
                .await
                .expect("the close finished")
                .unwrap();
            tokio::time::timeout(BOUND, reaped)
                .await
                .expect("the survivor ended")
                .unwrap();
            daemon.close_all().await;
        },
    );
}

#[test]
fn a_close_waits_for_a_stubborn_survivor_without_the_spawn_lock() {
    isolated(
        "single_resumer::a_close_waits_for_a_stubborn_survivor_without_the_spawn_lock",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let (record, mut agent, input, lines) = stubborn_survivor(&daemon, &id, "claude").await;
            daemon.seed(vec![record]).await;

            let close = tokio::spawn(close_from_phone(&daemon, daemon.service.epoch));
            let _lines = said(lines, "term").await;

            assert!(daemon.service.spawn_lock.try_lock().is_ok());
            assert!(daemon.service.machine_controllers.try_lock().is_ok());
            assert!(matches!(
                local_resume(&daemon, "during".into(), &id).await.unwrap(),
                Err(SpawnError::AgentSurvived { .. })
            ));
            let reaped = tokio::task::spawn_blocking(move || agent.wait().unwrap());
            tokio::time::timeout(BOUND, close)
                .await
                .expect("the close finished")
                .unwrap()
                .unwrap();
            tokio::time::timeout(BOUND, reaped)
                .await
                .expect("the survivor ended")
                .unwrap();
            drop(input);
            daemon.close_all().await;
        },
    );
}

type Lines = std::io::Lines<std::io::BufReader<std::process::ChildStdout>>;

/// The next line the process printed, which must be `expected`.
async fn said(mut lines: Lines, expected: &'static str) -> Lines {
    tokio::time::timeout(
        BOUND,
        tokio::task::spawn_blocking(move || {
            assert_eq!(lines.next().unwrap().unwrap(), expected);
            lines
        }),
    )
    .await
    .expect("the survivor answered")
    .unwrap()
}

/// A recorded survivor running `name` that reports SIGTERM and stays, until SIGKILL.
async fn stubborn_survivor(
    daemon: &Daemon,
    id: &str,
    name: &str,
) -> (
    PaneRecord,
    std::process::Child,
    Option<std::process::ChildStdin>,
    Lines,
) {
    let script = daemon.repo.join(name);
    std::fs::write(
        &script,
        "trap 'echo term' TERM\nexec 3<&0\ncat <&3 >/dev/null &\necho ready\n\
         while kill -0 $! 2>/dev/null; do wait $!; done\n",
    )
    .unwrap();
    let program = script.to_string_lossy().into_owned();
    let (record, mut child) = survivor(daemon, id, &["/bin/sh", &program]);
    let input = child.stdin.take();
    let lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let lines = said(lines, "ready").await;
    (record, child, input, lines)
}

#[test]
fn a_close_removes_the_pane_a_retry_opened_while_it_waited() {
    isolated(
        "single_resumer::a_close_removes_the_pane_a_retry_opened_while_it_waited",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            // A leftover shell: a close ends it, and it does not block a Retry.
            let (record, mut shell, input, lines) =
                stubborn_survivor(&daemon, &id, "leftover.sh").await;
            daemon.seed(vec![record]).await;
            let tab = SharedTab {
                id: "tab".into(),
                kind: "terminal".into(),
                label: "tab".into(),
                pinned: false,
                custom_label: None,
                unpinned: false,
                pane_tree: Some(SharedPane::leaf("leaf", "survivor")),
                content: None,
            };
            daemon
                .service
                .put_layout_for("ws", None, 0, vec![tab])
                .await
                .unwrap();

            let close = tokio::spawn(close_from_phone(&daemon, daemon.service.epoch));
            let _lines = said(lines, "term").await;
            tokio::time::timeout(BOUND, daemon.service.retry_pane_restore("survivor"))
                .await
                .expect("the retry finished")
                .unwrap();
            assert_ne!(daemon.current("survivor").session_id, "survivor");

            let reaped = tokio::task::spawn_blocking(move || shell.wait().unwrap());
            tokio::time::timeout(BOUND, close)
                .await
                .expect("the close finished")
                .unwrap()
                .unwrap();
            tokio::time::timeout(BOUND, reaped)
                .await
                .expect("the shell ended")
                .unwrap();
            drop(input);

            assert!(daemon.service.layout_for("ws", None).tabs.is_empty());
            assert!(daemon.service.terminal_service.list_sessions().is_empty());
            assert_eq!(daemon.current("survivor").state, PaneState::Closed);
        },
    );
}

#[test]
fn a_close_that_races_a_running_restore_leaves_nothing_behind() {
    isolated(
        "single_resumer::a_close_that_races_a_running_restore_leaves_nothing_behind",
        |daemon| async move {
            let id = uuid();
            daemon.store(&id, &daemon.repo);
            let mut record = daemon.agent("parked", &id);
            record.state = PaneState::NotRunning;
            record.continuity.state = PaneContinuityState::Failed;
            daemon.seed(vec![record]).await;
            let (spawned, mut spawns) = tokio::sync::mpsc::unbounded_channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let released = std::sync::Mutex::new(released);
            *daemon.service.workspace_service.transaction_probe.write() =
                Some(Arc::new(move |stage| {
                    if stage == "sessionSpawned" {
                        spawned.send(()).expect("the test waits");
                        // A closed channel releases too, so a failed test cannot hang.
                        let _ = released.lock().unwrap().recv_timeout(BOUND);
                    }
                }));
            let service = daemon.service.clone();
            let retry = tokio::spawn(async move { service.retry_pane_restore("parked").await });
            tokio::time::timeout(BOUND, spawns.recv())
                .await
                .expect("the restore spawned")
                .unwrap();
            let replacement = daemon.current("parked").session_id;
            // Watched before the close, so the watch names the process the held restore spawned.
            let pid = daemon
                .service
                .terminal_service
                .get_session(&replacement)
                .and_then(|session| session.pid())
                .expect("the restore spawned a process");
            let exit = ExitWatch::observe(pid).unwrap();

            tokio::time::timeout(BOUND, daemon.service.handle_close("parked"))
                .await
                .expect("the close does not wait for the restore")
                .unwrap();
            release.send(()).unwrap();
            tokio::time::timeout(BOUND, retry)
                .await
                .expect("the restore finished")
                .unwrap()
                .expect_err("a closed pane is not restored");
            match exit {
                ExitObservation::Exited => {}
                ExitObservation::Watch(watch) => tokio::time::timeout(BOUND, watch.exited())
                    .await
                    .expect("the restored process ended")
                    .unwrap(),
                ExitObservation::Unsupported => panic!("no exit events on this host"),
            }

            assert!(daemon.service.terminal_service.list_sessions().is_empty());
            let file = daemon.service.pane_continuity.records();
            assert_eq!(file.records[replacement.as_str()].state, PaneState::Closed);
            assert_eq!(file.records["parked"].state, PaneState::Closed);
        },
    );
}

#[test]
fn a_slow_retry_does_not_block_the_retry_of_another_pane() {
    isolated(
        "single_resumer::a_slow_retry_does_not_block_the_retry_of_another_pane",
        |daemon| async move {
            let (slow, quick) = (uuid(), uuid());
            let mut agent = closed_agent_still_exiting(&daemon, &slow).await;
            daemon.store(&quick, &daemon.repo);
            let parked = |session_id: &str, conversation_id: &str| {
                let mut record = daemon.agent(session_id, conversation_id);
                record.state = PaneState::NotRunning;
                record.continuity.state = PaneContinuityState::Failed;
                record
            };
            daemon
                .seed(vec![parked("slow", &slow), parked("quick", &quick)])
                .await;
            let (waiting, mut waits) = tokio::sync::mpsc::unbounded_channel();
            *daemon.service.workspace_service.transaction_probe.write() =
                Some(Arc::new(move |stage| {
                    if stage == "sessionAwaitingClosingAgent" {
                        let _ = waiting.send(());
                    }
                }));
            let service = daemon.service.clone();
            let first = tokio::spawn(async move { service.retry_pane_restore("slow").await });
            tokio::time::timeout(BOUND, waits.recv())
                .await
                .expect("the first retry waits for the old agent")
                .unwrap();

            tokio::time::timeout(BOUND, daemon.service.retry_pane_restore("quick"))
                .await
                .expect("the second retry is not blocked")
                .unwrap();
            assert!(!first.is_finished());

            drop(agent.stdin.take());
            tokio::time::timeout(BOUND, first)
                .await
                .expect("the first retry finished")
                .unwrap()
                .unwrap();
            agent.wait().unwrap();
            daemon.close_all().await;
        },
    );
}
