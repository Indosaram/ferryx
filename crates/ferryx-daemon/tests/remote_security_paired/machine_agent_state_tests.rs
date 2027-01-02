use crate::daemon::{
    agent_state::AgentState,
    protocol::{
        AgentProviderSession, AgentProviderSessionKey, AgentStateOrigin, DaemonRequest,
        DaemonResponse,
    },
    server::DaemonServer,
};
use crate::paired_host::{
    client::{MachineClient, Operation, OperationRequest, OperationResult},
    service::PairedHostService,
};
use crate::remote::{
    auth::{DeviceAccessScope, DevicePermission},
    machine_protocol as m,
};
use crate::terminal::{
    output_hub::TerminalOutputHub,
    paired_daemon::{Descriptor, Proxy},
};
use crate::test_support::LayoutNews;
use ferryx_remote_gateway::machine_backend::AsMachineDaemonBackend as _;
use std::{path::Path, sync::Arc, time::Duration};

struct TestSink {
    records: parking_lot::Mutex<Vec<AgentState>>,
    /// Provider ids that arrived marked as read from the launch arguments.
    launch_argv_ids: parking_lot::Mutex<Vec<String>>,
}

impl TestSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            records: parking_lot::Mutex::new(Vec::new()),
            launch_argv_ids: parking_lot::Mutex::new(Vec::new()),
        })
    }

    fn snapshots(&self) -> Vec<AgentState> {
        self.records.lock().clone()
    }
}

impl crate::terminal::remote::AgentStateSink for TestSink {
    fn accept(&self, state: AgentState) -> bool {
        self.records.lock().push(state);
        true
    }

    fn accept_launch_argv(&self, state: AgentState) -> bool {
        let id = state.provider_session.as_ref().map(|ps| ps.id.clone());
        self.launch_argv_ids.lock().extend(id);
        self.accept(state)
    }
}

/// Waits until `session_id` has drawn visible text: its output holds a printable character
/// outside escape sequences.
async fn pane_shows_text(host: &DaemonServer, session_id: &str) {
    fn visible(bytes: &[u8]) -> bool {
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                0x1b => {
                    index += 1;
                    match bytes.get(index) {
                        // CSI: parameters up to a final byte.
                        Some(b'[') => {
                            index += 1;
                            while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) {
                                index += 1;
                            }
                        }
                        // OSC: up to BEL or ST.
                        Some(b']') => {
                            while index < bytes.len()
                                && bytes[index] != 0x07
                                && !(bytes[index] == b'\\' && bytes[index - 1] == 0x1b)
                            {
                                index += 1;
                            }
                        }
                        _ => {}
                    }
                }
                byte if byte.is_ascii_graphic() || byte >= 0x80 => return true,
                _ => {}
            }
            index += 1;
        }
        false
    }
    let (mut output, mut live) = host
        .terminal_service()
        .output_hub()
        .observe_for_test(session_id)
        .expect("the pane publishes output");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !visible(&output) {
            let chunk = live.recv().await.expect("the pane stays open");
            output.extend_from_slice(&chunk.bytes);
        }
    })
    .await
    .expect("the pane draws its first screen");
}

struct Fixture {
    tasks: tokio::task::JoinSet<()>,
    host: Arc<DaemonServer>,
    host_state: Arc<crate::remote::state::RemoteGatewayState>,
    origin: String,
    paired_service: PairedHostService,
}

impl Fixture {
    async fn new(root: &Path) -> anyhow::Result<Self> {
        let host_data = root.join("host");
        std::fs::create_dir_all(&host_data)?;
        let desktop_data = root.join("desktop");
        std::fs::create_dir_all(&desktop_data)?;

        let mut tasks = tokio::task::JoinSet::new();
        let relay_path = root.join("relay-keys.json");
        let relay = ferryx_foundation::blocking::run_blocking(move || {
            ferryx_relay::relay_server::RelayState::new_with_key_store(vec![], relay_path).map_err(
                |error| ferryx_foundation::ipc_error::IpcError::internal(error.to_string()),
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", relay_listener.local_addr()?);
        tasks.spawn(async move {
            axum::serve(
                relay_listener,
                ferryx_relay::relay_server::relay_router(relay)
                    .into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let host = ferryx_foundation::blocking::run_blocking({
            let host_data = host_data.clone();
            move || {
                Ok(Arc::new(DaemonServer::new_with_paths(
                    Some(host_data.join("config")),
                    Some(host_data.join("auth")),
                )))
            }
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let host_state = host.remote_state().clone();
        // Agent control is off on a fresh host; these round trips drive it, so the owner turns it on.
        host_state.agent_control_policy.set_enabled(true);
        host.configure_gateway(crate::remote::state::RemoteGatewayConfig {
            mode: crate::remote::state::RemoteNetworkMode::Relay,
            port: 0,
            relay_url: Some(origin.clone()),
            ..Default::default()
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

        let paired_service = PairedHostService::open_test_loopback(desktop_data);

        Ok(Self {
            tasks,
            host,
            host_state,
            origin,
            paired_service,
        })
    }

    async fn pair(&self) -> anyhow::Result<crate::paired_host::inventory::HostView> {
        crate::paired_host::test_e2e_relay::pair_gateway(
            &self.paired_service,
            &self.host_state,
            &self.origin,
        )
        .await
    }

    async fn close(mut self) {
        let sessions = self.host.terminal_service().list_sessions();
        for session_id in sessions {
            match self
                .host
                .terminal_service()
                .close_session(&session_id)
                .await
            {
                Ok(()) | Err(crate::terminal::PtyError::SessionNotFound(_)) => {}
                Err(err) => panic!("fixture session close failed for {session_id}: {err:?}"),
            }
        }
        // The host's agent-stamp writer writes into `host/` after a batching window; it must be
        // finished before the caller removes the directory.
        let host_state = Arc::clone(&self.host_state);
        ferryx_foundation::blocking::run_blocking(move || {
            host_state.finish_agent_stamp_writer();
            Ok(())
        })
        .await
        .unwrap();
        self.tasks.shutdown().await;
    }
}

async fn register_workspace(
    state: &Arc<crate::remote::state::RemoteGatewayState>,
    root: &Path,
) -> anyhow::Result<String> {
    let services = state.machine_services.as_ref().expect("machine services");
    let workspaces = Arc::clone(&services.workspaces);
    let root = root.to_string_lossy().into_owned();
    ferryx_foundation::blocking::run_blocking(move || {
        workspaces
            .register_machine(&root)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))
}

/// Through a real relay and host: attach carries the newest tail, and the rest crosses the wire
/// only once this side asks for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_history_crosses_the_relay_only_when_asked_for() {
    let root = tempfile::tempdir().unwrap();
    let host_root = root.path().join("remote-workspace");
    std::fs::create_dir_all(&host_root).unwrap();
    let host_root = std::fs::canonicalize(&host_root).unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let host_view = fixture.pair().await.unwrap();
    let workspace_id = register_workspace(&fixture.host_state, &host_root)
        .await
        .unwrap();
    let client = MachineClient::new();
    let created = client
        .execute(
            &fixture.paired_service,
            OperationRequest {
                host_id: host_view.host_id.clone(),
                generation: host_view.generation,
                operation: Operation::CreateSession {
                    request: m::CreateSessionRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        workspace_id,
                        worktree: None,
                        worktree_path: None,
                        cols: 80,
                        rows: 24,
                        inherit_from_session_id: None,
                        cwd_relative: None,
                        startup: m::Startup::Shell,
                        shell: None,
                        opener: None,
                    },
                },
            },
        )
        .await
        .unwrap();
    let OperationResult::CreateSession(session) = created.result else {
        panic!("expected a created session");
    };
    let target = session.target.clone();
    let line = |index: usize| format!("HISTORY_{index:05}_{}\r\n", "z".repeat(700));
    let host_hub = fixture.host.terminal_service().output_hub();
    for index in 0..4000 {
        host_hub
            .publish(&target.session_id, line(index).into_bytes())
            .unwrap();
    }

    let hub = Arc::new(TerminalOutputHub::for_daemon());
    let mut proxy = Proxy::new(
        Descriptor {
            host_id: host_view.host_id.clone(),
            generation: host_view.generation,
            target,
            after_sequence: None,
        },
        hub.clone(),
    )
    .unwrap();
    let mut output = hub
        .subscribe_with_sequence(proxy.id(), None)
        .unwrap()
        .receiver;
    proxy
        .reattach(&client, &fixture.paired_service)
        .await
        .unwrap();
    let mut received = Vec::new();
    let mut receive_until = async |proxy: &mut Proxy, needle: &[u8]| {
        tokio::time::timeout(Duration::from_secs(20), async {
            let from = received.len();
            loop {
                while let Ok(chunk) = output.try_recv() {
                    received.extend_from_slice(&chunk.bytes);
                }
                if memchr::memmem::find(&received[from..], needle).is_some() {
                    return received[from..].to_vec();
                }
                proxy.receive().await.unwrap();
            }
        })
        .await
        .expect("bounded receive")
    };
    let tail = receive_until(&mut proxy, line(3999).as_bytes()).await;
    assert!(memchr::memmem::find(&tail, line(0).as_bytes()).is_none());
    assert!(tail.len() <= crate::terminal::machine_output::MACHINE_OUTPUT_BYTES);

    proxy.load_history().await.unwrap();
    let marker = crate::terminal::paired_daemon::HISTORY_REBUILT;
    let rebuilt = receive_until(&mut proxy, marker).await;
    for index in [0, 1999, 3999] {
        assert!(
            memchr::memmem::find(&rebuilt, line(index).as_bytes()).is_some(),
            "line {index} missing after the history landed"
        );
    }
    eprintln!(
        "attach_bytes={} history_bytes={}",
        tail.len(),
        rebuilt.len()
    );
    drop(proxy);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn machine_terminal_websocket_publishes_authoritative_agent_state_and_ignores_unrelated() {
    let root = tempfile::tempdir().unwrap();
    let host_root = root.path().join("remote-workspace");
    std::fs::create_dir_all(&host_root).unwrap();
    let host_root = std::fs::canonicalize(&host_root).unwrap();

    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host_view = fixture
            .pair()
            .await
            .map_err(|e| anyhow::anyhow!("pairing failed: {e}"))?;
        let workspace_id = register_workspace(&fixture.host_state, &host_root)
            .await
            .map_err(|e| anyhow::anyhow!("register workspace failed: {e}"))?;

        let machine_client = MachineClient::new();

        let session_req = m::CreateSessionRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: workspace_id.clone(),
            worktree: None,
            worktree_path: None,
            cols: 80,
            rows: 24,
            inherit_from_session_id: None,
            cwd_relative: None,
            startup: m::Startup::Shell,
            shell: None,
            opener: None,
        };

        let op_res = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::CreateSession {
                        request: session_req,
                    },
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("CreateSession error: {:?}", e))?;

        let session = match op_res.result {
            OperationResult::CreateSession(s) => s,
            other => panic!("expected CreateSession result, got: {:?}", other),
        };
        let target = session.target.clone();

        let host_session_service = fixture.host.session_service();

        let initial_agent_state = AgentState {
            session_id: target.session_id.clone(),
            state: "working".into(),
            agent: Some("omo".into()),
            provider_session: Some(AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: "initial-provider-id-42".into(),
                transcript_path: None,
            }),
            detail: Some("analyzing codebase".into()),
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        };
        // The host knows this conversation only from the agent's launch arguments.
        host_session_service
            .agent_state_hub()
            .publish_canonical_launch_argv(initial_agent_state);

        let unrelated_session_id = uuid::Uuid::new_v4().to_string();
        host_session_service.publish_agent_state_for_test(AgentState {
            session_id: unrelated_session_id.clone(),
            state: "done".into(),
            agent: Some("unrelated-agent".into()),
            provider_session: Some(AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::ConversationId,
                id: "unrelated-conv-id".into(),
                transcript_path: None,
            }),
            detail: None,
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });

        let descriptor = Descriptor {
            host_id: host_view.host_id.clone(),
            generation: host_view.generation,
            target: target.clone(),
            after_sequence: None,
        };
        let hub = Arc::new(TerminalOutputHub::new(1024));
        let mut proxy = Proxy::new(descriptor, hub.clone())
            .map_err(|e| anyhow::anyhow!("Proxy::new failed: {:?}", e))?;

        let sink = TestSink::new();
        proxy.set_agent_sink(sink.clone());

        proxy
            .reattach(&machine_client, &fixture.paired_service)
            .await
            .map_err(|e| anyhow::anyhow!("proxy reattach failed: {:?}", e))?;

        let receive_initial = async {
            loop {
                if let Some(state) = sink.snapshots().into_iter().find(|s| s.state == "working") {
                    return Ok::<AgentState, anyhow::Error>(state);
                }
                proxy
                    .receive()
                    .await
                    .map_err(|e| anyhow::anyhow!("proxy receive error: {:?}", e))?;
            }
        };

        let captured_initial: AgentState =
            tokio::time::timeout(Duration::from_secs(10), receive_initial)
                .await
                .map_err(|_| {
                    anyhow::anyhow!("timeout waiting for initial agent state via websocket")
                })??;

        assert_eq!(captured_initial.session_id, proxy.id());
        assert_eq!(captured_initial.state, "working");
        assert_eq!(
            captured_initial.provider_session.as_ref().unwrap().id,
            "initial-provider-id-42"
        );
        assert_eq!(
            captured_initial.detail.as_deref(),
            Some("analyzing codebase")
        );

        host_session_service.publish_agent_state_for_test(AgentState {
            session_id: "another-unrelated-session".into(),
            state: "working".into(),
            agent: Some("other".into()),
            provider_session: Some(AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: "unrelated-barrier-id".into(),
                transcript_path: None,
            }),
            detail: None,
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });

        let rotated_agent_state = AgentState {
            session_id: target.session_id.clone(),
            state: "waiting".into(),
            agent: Some("omo".into()),
            provider_session: Some(AgentProviderSession {
                launcher: None,
                key: AgentProviderSessionKey::SessionId,
                id: "rotated-provider-id-99".into(),
                transcript_path: None,
            }),
            detail: Some("blocked on user confirmation".into()),
            origin: AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        };
        host_session_service.publish_agent_state_for_test(rotated_agent_state);

        let receive_rotation = async {
            loop {
                if let Some(state) = sink.snapshots().into_iter().find(|s| s.state == "waiting") {
                    return Ok::<AgentState, anyhow::Error>(state);
                }
                proxy
                    .receive()
                    .await
                    .map_err(|e| anyhow::anyhow!("proxy receive error: {:?}", e))?;
            }
        };

        let captured_rotated: AgentState =
            tokio::time::timeout(Duration::from_secs(10), receive_rotation)
                .await
                .map_err(|_| {
                    anyhow::anyhow!("timeout waiting for rotated agent state via websocket")
                })??;

        assert_eq!(captured_rotated.session_id, proxy.id());
        assert_eq!(captured_rotated.state, "waiting");
        assert_eq!(
            captured_rotated.provider_session.as_ref().unwrap().id,
            "rotated-provider-id-99"
        );
        assert_eq!(
            captured_rotated.detail.as_deref(),
            Some("blocked on user confirmation")
        );

        let all_recorded = sink.snapshots();
        assert_eq!(
            all_recorded.len(),
            2,
            "sink must only receive the 2 own states, got: {:?}",
            all_recorded
        );
        assert_eq!(
            all_recorded[0].provider_session.as_ref().unwrap().id,
            "initial-provider-id-42"
        );
        assert_eq!(
            all_recorded[1].provider_session.as_ref().unwrap().id,
            "rotated-provider-id-99"
        );
        // The mark crosses the wire with the id it describes, and only with that one.
        assert_eq!(*sink.launch_argv_ids.lock(), ["initial-provider-id-42"]);

        let close_req = m::CloseSessionRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            daemon_epoch: target.daemon_epoch,
            remove_panes: false,
        };
        let close_res = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::CloseSession {
                        session_id: target.session_id.clone(),
                        request: close_req,
                    },
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("CloseSession error: {:?}", e))?;
        assert!(matches!(
            close_res.result,
            OperationResult::CloseSession(())
        ));
        proxy
            .detach()
            .await
            .map_err(|e| anyhow::anyhow!("detach error: {:?}", e))?;
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    root.close().unwrap();
    outcome.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loopback_relay_round_trips_agent_control_list_send_and_read() {
    let root = tempfile::tempdir().unwrap();
    let host_root = root.path().join("remote-workspace");
    std::fs::create_dir_all(&host_root).unwrap();
    let host_root = std::fs::canonicalize(&host_root).unwrap();

    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host_view = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &host_root).await?;
        let machine_client = MachineClient::new();
        let created = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id,
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let session = match created.result {
            OperationResult::CreateSession(session) => session,
            other => anyhow::bail!("expected a session, got {other:?}"),
        };

        let listed = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::AgentControl {
                        op: ferryx_agent_control_proto::AgentControlOp::List,
                        fence: None,
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("agent list: {error:?}"))?;
        let listed = match listed.result {
            OperationResult::AgentControl(value) => value,
            other => anyhow::bail!("expected agent list, got {other:?}"),
        };
        let sessions = listed["sessions"].as_array().expect("sessions");
        assert!(
            sessions
                .iter()
                .any(|entry| entry["sessionId"] == session.target.session_id),
            "the created pane is visible over agent control: {listed}"
        );

        // The pane runs a plain shell, which the one typing gate refuses on every path (no chat
        // input is typed into a shell, sps root audit D1): the refusal crosses the relay as the
        // host's `UNSUPPORTED` under the caller's request id, and is audited under the device.
        let sent = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::AgentControl {
                        op: ferryx_agent_control_proto::AgentControlOp::Send {
                            expected_conversation_id: None,
                            session_id: session.target.session_id.clone(),
                            text: "echo ferryx-agent-control".into(),
                            request_id: Some("relay-agent-send-1".into()),
                        },
                        fence: None,
                    },
                },
            )
            .await;
        let refused = match sent {
            Err(error) => error,
            Ok(sent) => anyhow::bail!("a send into a plain shell was typed: {:?}", sent.result),
        };
        assert_eq!(refused.code, "UNSUPPORTED", "{refused:?}");
        assert_eq!(refused.request_id.as_deref(), Some("relay-agent-send-1"));

        let read = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::AgentControl {
                        op: ferryx_agent_control_proto::AgentControlOp::Read {
                            session_id: session.target.session_id.clone(),
                        },
                        fence: None,
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("agent read: {error:?}"))?;
        let read = match read.result {
            OperationResult::AgentControl(value) => value,
            other => anyhow::bail!("expected agent read, got {other:?}"),
        };
        assert_eq!(read["session"]["sessionId"], session.target.session_id);

        // The success half: once an agent runs in the pane (its own report says so and it reads
        // idle), the same send crosses the relay, is accepted, and is audited under the device.
        // An agent reports idle only after it drew its screen, and the typing gate reads that
        // screen before the first byte (an unreadable or empty one types nothing). The faked
        // agent stands over a shell, whose first screen a Windows ConPTY may still be drawing:
        // wait until the pane shows text, as a real idle agent's does.
        pane_shows_text(&fixture.host, &session.target.session_id).await;
        fixture
            .host
            .session_service()
            .publish_agent_state_for_test(AgentState {
                session_id: session.target.session_id.clone(),
                state: "idle".into(),
                agent: Some("claude".into()),
                provider_session: None,
                detail: None,
                origin: AgentStateOrigin::Agent,
                outcome: None,
                kind: None,
            });
        crate::test_support::read_as_idle_agent(
            &fixture.host_state.agent_events,
            &session.target.session_id,
        );
        // What the host's typing gate saw, printed when the send is refused.
        let gate = || {
            let bus = &fixture.host_state.agent_events;
            format!(
                "verdict {:?}; latest {:?}; input settles {:?}; audit {:?}",
                ferryx_daemon::remote::server::agent_control_service::typing_gate::verdict(
                    &fixture.host_state,
                    &session.target.session_id,
                    None,
                ),
                bus.latest(&session.target.session_id),
                bus.input_settles_at(
                    &session.target.session_id,
                    ferryx_agent_control::delivery::input_settle_horizon(),
                )
                .map(|at| at.saturating_duration_since(tokio::time::Instant::now())),
                fixture.host_state.agent_control_audit.recent(),
            )
        };
        let sent = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::AgentControl {
                        op: ferryx_agent_control_proto::AgentControlOp::Send {
                            expected_conversation_id: None,
                            session_id: session.target.session_id.clone(),
                            text: "echo ferryx-agent-control".into(),
                            request_id: Some("relay-agent-send-2".into()),
                        },
                        fence: None,
                    },
                },
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "agent send to a running agent: {error:?}; gate after: {}",
                    gate()
                )
            })?;
        match sent.result {
            OperationResult::AgentControl(value) => {
                assert_eq!(value["receipt"]["stage"], "accepted", "{value}");
            }
            other => anyhow::bail!("expected agent send, got {other:?}"),
        }

        let audit = fixture.host_state.agent_control_audit.recent();
        assert!(
            audit.iter().any(|record| record.op == "send"
                && record.device_id != "owner"
                && record.code == "UNSUPPORTED"),
            "the refused remote send is audited with the paired device id: {audit:?}"
        );
        assert!(
            audit.iter().any(|record| record.op == "send"
                && record.device_id != "owner"
                && record.code == "OK"
                && record.request_id.as_deref() == Some("relay-agent-send-2")),
            "the accepted remote send is audited with the paired device id: {audit:?}"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The HTTP gateway's stop for a paired computer's pane, through a real paired host over the
/// relay: the receipt names the paired host, the host typed the interrupt, and the gateway
/// side wrote exactly one audit line, under the calling device (not "owner").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gateway_stop_for_a_paired_session_ref_is_forwarded_and_audited_once_under_the_device() {
    let root = tempfile::tempdir().unwrap();
    let host_root = root.path().join("remote-workspace");
    std::fs::create_dir_all(&host_root).unwrap();
    let host_root = std::fs::canonicalize(&host_root).unwrap();

    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host_view = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &host_root).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id,
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let session = match created.result {
            OperationResult::CreateSession(session) => session,
            other => anyhow::bail!("expected a session, got {other:?}"),
        };

        // The desktop's own gateway, sharing the paired-host inventory the fixture paired.
        let desktop_root = root.path().join("desktop-gateway");
        let mut desktop = DaemonServer::new_with_paths(
            Some(desktop_root.join("config")),
            Some(desktop_root.join("auth")),
        );
        desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
        let state = Arc::clone(desktop.remote_state());
        state.agent_control_policy.set_enabled(true);
        let auth = &state.auth_manager;
        let pin = auth
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let (token, _) = auth
            .exchange_pairing_code(&pin, "phone")
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let device = auth
            .validate_token(&token)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        state.agent_control_policy.restrict_to([device.id.clone()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = crate::remote::server::create_remote_router(Arc::clone(&state));
        let server = tokio::spawn(async move { axum::serve(listener, router).await });

        let response = reqwest::Client::builder()
            .no_proxy()
            .build()?
            // A paired computer's id is a URL, so its ref is one percent-encoded path segment.
            .post(format!(
                "http://{addr}/api/v1/sessions/{}/stop",
                url::form_urlencoded::byte_serialize(
                    format!("{}:{}", host_view.host_id, session.target.session_id).as_bytes()
                )
                .collect::<String>()
            ))
            .bearer_auth(&token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("")
            .send()
            .await?;
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await?;
        server.abort();
        anyhow::ensure!(status == 200, "{status}: {body}");
        assert_eq!(body["receipt"]["stage"], "accepted", "{body}");
        assert_eq!(
            body["receipt"]["target"]["hostId"], host_view.host_id,
            "the receipt names the paired host: {body}"
        );

        let audit = state.agent_control_audit.recent();
        assert_eq!(
            audit.len(),
            1,
            "exactly one gateway-side audit line: {audit:?}"
        );
        assert_eq!(
            (
                audit[0].op.as_str(),
                audit[0].device_id.as_str(),
                audit[0].code.as_str()
            ),
            ("stop", device.id.as_str(), "OK")
        );
        assert!(
            audit[0].request_id.is_some(),
            "a request id was minted before the forward"
        );
        let host_stops: Vec<_> = fixture
            .host_state
            .agent_control_audit
            .recent()
            .into_iter()
            .filter(|record| record.op == "stop")
            .collect();
        assert_eq!(
            host_stops.len(),
            1,
            "the paired host executed exactly one stop: {host_stops:?}"
        );
        assert_eq!(
            host_stops[0].request_id, audit[0].request_id,
            "the id minted at the gateway is the id the host executed"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Removing an SSH project ends the PTYs its panes opened on the target's daemon. Those panes are
/// paired proxies, and a proxy detach alone left the target PTY running with no pane; a pure
/// detach (GUI disconnect, reattach, drag) still leaves it running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_an_ssh_project_stops_its_target_daemon_sessions() {
    let root = tempfile::tempdir().unwrap();
    let workspace = std::fs::canonicalize(root.path())
        .unwrap()
        .join("ssh-target-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &workspace).await?;
        let client = MachineClient::new();
        let create = || async {
            let created = client
                .execute(
                    &fixture.paired_service,
                    OperationRequest {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        operation: Operation::CreateSession {
                            request: m::CreateSessionRequest {
                                request_id: uuid::Uuid::new_v4().to_string(),
                                workspace_id: workspace_id.clone(),
                                worktree: None,
                                worktree_path: None,
                                cols: 80,
                                rows: 24,
                                inherit_from_session_id: None,
                                cwd_relative: None,
                                startup: m::Startup::Shell,
                                shell: None,
                                opener: None,
                            },
                        },
                    },
                )
                .await
                .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
            match created.result {
                OperationResult::CreateSession(session) => Ok(session),
                other => anyhow::bail!("expected a session, got {other:?}"),
            }
        };
        let removed = create().await?;
        let detached = create().await?;

        let desktop_root = root.path().join("desktop-daemon");
        let mut desktop = DaemonServer::new_with_paths(
            Some(desktop_root.join("config")),
            Some(desktop_root.join("auth")),
        );
        desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
        let terminal = desktop.terminal_service();
        let ssh_project = "ssh:removed-project";
        let install = |target: &m::RemoteTerminalTarget, project: &str| {
            let proxy = Proxy::new(
                Descriptor {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    target: target.clone(),
                    after_sequence: None,
                },
                terminal.output_hub().clone(),
            )
            .unwrap();
            let id = terminal.paired().install(proxy).unwrap();
            desktop
                .session_service()
                .record_ssh_paired_pane_for_test(&id, project);
            id
        };
        let removed_id = install(&removed.target, ssh_project);
        let detached_id = install(&detached.target, "ssh:kept-project");

        let host_sessions = || fixture.host.terminal_service().list_sessions();
        anyhow::ensure!(host_sessions().contains(&removed.target.session_id));
        anyhow::ensure!(host_sessions().contains(&detached.target.session_id));

        terminal
            .paired()
            .detach(&detached_id)
            .await
            .map_err(anyhow::Error::msg)?;
        desktop
            .session_service()
            .handle_unregister_workspace(ssh_project)
            .await
            .map_err(anyhow::Error::msg)?;

        let remaining = host_sessions();
        assert!(
            !remaining.contains(&removed.target.session_id),
            "Remove Project must end the target PTY: {remaining:?}"
        );
        assert!(
            remaining.contains(&detached.target.session_id),
            "a pure detach must leave the target PTY running: {remaining:?}"
        );
        assert!(terminal.paired().descriptor(&removed_id).is_none());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A daemon restart loses each SSH pane's in-memory record while the target PTY and the paired
/// descriptor live on. Remove Project must still find those panes from the durable record and
/// stop their target PTYs. A pane whose host row this desktop has forgotten can never be reached
/// again, so it counts as closed instead of failing every later close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_an_ssh_project_after_a_restart_still_stops_its_target_sessions() {
    let root = tempfile::tempdir().unwrap();
    let workspace = std::fs::canonicalize(root.path())
        .unwrap()
        .join("ssh-target-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &workspace).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: workspace_id.clone(),
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(session) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };

        let desktop_root = root.path().join("desktop-daemon");
        let mut desktop = DaemonServer::new_with_paths(
            Some(desktop_root.join("config")),
            Some(desktop_root.join("auth")),
        );
        desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
        let terminal = desktop.terminal_service();
        let sessions = desktop.session_service();
        let ssh_project = "ssh:restarted-project";
        let install = |host_id: &str, target: m::RemoteTerminalTarget| {
            let proxy = Proxy::new(
                Descriptor {
                    host_id: host_id.to_owned(),
                    generation: host.generation,
                    target,
                    after_sequence: None,
                },
                terminal.output_hub().clone(),
            )
            .unwrap();
            let id = terminal.paired().install(proxy).unwrap();
            sessions.record_ssh_paired_pane_for_test(&id, ssh_project);
            id
        };
        let reachable = install(&host.host_id, session.target.clone());
        let forgotten = install(
            "https://relay.invalid/host/forgotten",
            m::RemoteTerminalTarget {
                machine_id: "forgotten".into(),
                daemon_epoch: session.target.daemon_epoch,
                session_id: uuid::Uuid::new_v4().to_string(),
            },
        );
        let host_sessions = || fixture.host.terminal_service().list_sessions();
        anyhow::ensure!(host_sessions().contains(&session.target.session_id));

        // The restart: the proxies stop and the in-memory records go; the stored descriptors
        // and the durable pane records stay.
        for id in [&reachable, &forgotten] {
            terminal
                .paired()
                .detach(id)
                .await
                .map_err(anyhow::Error::msg)?;
            sessions.forget_in_memory_ownership_for_test(id);
        }
        anyhow::ensure!(terminal.paired().descriptor(&reachable).is_some());

        sessions
            .handle_unregister_workspace(ssh_project)
            .await
            .map_err(anyhow::Error::msg)?;
        let remaining = host_sessions();
        assert!(
            !remaining.contains(&session.target.session_id),
            "Remove Project after a restart must end the target PTY: {remaining:?}"
        );
        assert!(terminal.paired().descriptor(&reachable).is_none());
        assert!(
            terminal.paired().descriptor(&forgotten).is_none(),
            "a pane of a forgotten host counts as closed"
        );
        assert!(
            sessions.durable_ssh_panes_for_test().is_empty(),
            "every durable record of the project is gone"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A paired proxy pane is the owner's to record: no record path of this daemon writes one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paired_proxy_pane_is_not_recorded() {
    use ferryx_daemon::daemon::pane_continuity::store::PaneContinuityStore;

    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let desktop_root = root.path().join("desktop-daemon");
        let recorded = || {
            let on_disk = PaneContinuityStore::load(&desktop_root)
                .records()
                .records
                .contains_key(&local);
            on_disk || sessions.pane_records.get(&local).is_some()
        };
        assert!(!recorded(), "installing a proxy wrote a record");

        let (_output, ended) = tokio::sync::watch::channel(());
        sessions
            .record_adopted_panes(vec![(local.clone(), ended)])
            .await;
        sessions.sync_pane_records().await;
        assert!(!recorded(), "adoption or the record sync wrote a record");

        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("close: {error:?}"))?;
        assert!(!recorded(), "closing a proxy wrote a record");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A desktop daemon with one paired pane on `fixture`'s host.
async fn pane_on_host(
    fixture: &Fixture,
    root: &Path,
) -> anyhow::Result<(DaemonServer, String, String)> {
    let host = fixture.pair().await?;
    let desktop = desktop_daemon(fixture, root);
    let (local, remote) = pane_on(
        &desktop,
        &fixture.paired_service,
        &fixture.host_state,
        host,
        root,
    )
    .await?;
    Ok((desktop, local, remote))
}

/// One more paired pane of `desktop`, on the host `host` that `host_state` serves.
async fn pane_on(
    desktop: &DaemonServer,
    service: &PairedHostService,
    host_state: &Arc<crate::remote::state::RemoteGatewayState>,
    host: crate::paired_host::inventory::HostView,
    root: &Path,
) -> anyhow::Result<(String, String)> {
    let workspace = std::fs::canonicalize(root)?.join("intent-project");
    std::fs::create_dir_all(&workspace)?;
    let workspace_id = register_workspace(host_state, &workspace).await?;
    let created = MachineClient::new()
        .execute(
            service,
            OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: Operation::CreateSession {
                    request: m::CreateSessionRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        workspace_id,
                        worktree: None,
                        worktree_path: None,
                        cols: 80,
                        rows: 24,
                        inherit_from_session_id: None,
                        cwd_relative: None,
                        startup: m::Startup::Shell,
                        shell: None,
                        opener: None,
                    },
                },
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
    let OperationResult::CreateSession(session) = created.result else {
        anyhow::bail!("expected a session, got {:?}", created.result);
    };
    let remote = session.target.session_id.clone();
    let terminal = desktop.terminal_service();
    let proxy = Proxy::new(
        Descriptor {
            host_id: host.host_id,
            generation: host.generation,
            target: session.target,
            after_sequence: None,
        },
        terminal.output_hub().clone(),
    )
    .map_err(|error| anyhow::anyhow!("proxy: {error:?}"))?;
    let local = terminal
        .paired()
        .install(proxy)
        .map_err(anyhow::Error::msg)?;
    Ok((local, remote))
}

fn desktop_daemon(fixture: &Fixture, root: &Path) -> DaemonServer {
    let desktop_root = root.join("desktop-daemon");
    let mut desktop = DaemonServer::new_with_paths(
        Some(desktop_root.join("config")),
        Some(desktop_root.join("auth")),
    );
    desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
    desktop
}

async fn set_host_online(fixture: &Fixture, online: bool) -> anyhow::Result<()> {
    let mode = if online {
        crate::remote::state::RemoteNetworkMode::Relay
    } else {
        crate::remote::state::RemoteNetworkMode::Off
    };
    fixture
        .host
        .configure_gateway(crate::remote::state::RemoteGatewayConfig {
            mode,
            port: 0,
            relay_url: Some(fixture.origin.clone()),
            ..Default::default()
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if online {
        let relay = fixture
            .host_state
            .relay_client
            .read()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("relay client not published"))?;
        crate::paired_host::test_e2e_relay::relay_ready(&relay).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_close_of_an_unreachable_owner_is_sent_once_after_a_daemon_restart() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        set_host_online(&fixture, false).await?;

        // The user is answered once the intent is on disk, however long the host takes.
        tokio::time::timeout(
            Duration::from_secs(10),
            desktop.session_service().close_with(&local, true),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;
        let pending = desktop.session_service().close_intents().await;
        anyhow::ensure!(pending.len() == 1);
        // A restart ends the running send and what it queued on the resumable tunnel. Here
        // both belong to this test's process: left alone, the old request reaches the owner
        // when it returns, beside the new daemon's.
        let descriptor = desktop
            .terminal_service()
            .paired()
            .descriptor(&local)
            .ok_or_else(|| anyhow::anyhow!("descriptor"))?;
        crate::paired_host::secure_http::pause_machine_for_test(
            &fixture.origin,
            &descriptor.host_id,
            &descriptor.target.machine_id,
            Duration::ZERO,
        );
        let old = desktop.session_service().clone();
        old.expire_close_send_for_test(&descriptor.host_id);
        tokio::time::timeout(Duration::from_secs(30), async {
            while old.close_senders_for_test(&descriptor.host_id) > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        drop(old);
        drop(desktop);

        let desktop = desktop_daemon(&fixture, root.path());
        let sessions = desktop.session_service();
        // The daemon's own retry loop: one request may be spent on a connection that died
        // while the host was away.
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let (_contacts, heard) = tokio::sync::watch::channel(0_u64);
        sessions.spawn_close_intent_sender_for_test(heard);
        set_host_online(&fixture, true).await?;
        let (seen, ()) = answer_until(&mut held, Ok(()), async {
            while !sessions.close_intents().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        anyhow::ensure!(seen == [pending[0].request_id.clone()], "{seen:?}");
        anyhow::ensure!(!fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_close_whose_answer_was_lost_is_resent_with_its_id_after_a_restart_and_runs_once() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service().clone();
        let owner = fixture.host.session_service();
        let mut held = owner.hold_machine_closes_for_test();
        // Holds the owner's answer after the close has run. The gateway drops a close whose
        // caller left before it ran, so losing the answer any earlier loses the close too.
        let (ran, mut has_run) = tokio::sync::mpsc::unbounded_channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Mutex::new(released);
        *owner.workspace_service.transaction_probe.write() = Some(Arc::new(move |phase: &str| {
            if phase == "sessionBeforeResponse" {
                let _ = ran.send(());
                let _ = released.lock().unwrap().recv();
            }
        }));
        let closing = tokio::spawn({
            let sessions = sessions.clone();
            async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (first, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await
            .map_err(|_| anyhow::anyhow!("the close never reached the owner"))?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        let _ = reply.send(Ok(()));
        tokio::time::timeout(Duration::from_secs(30), has_run.recv())
            .await
            .map_err(|_| anyhow::anyhow!("the owner never finished the close"))?;
        let host_id = sessions.close_intents().await.remove(0).host_id;
        sessions.expire_close_send_for_test(&host_id);
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await
            .map_err(|_| anyhow::anyhow!("the user's close never returned"))??
            .map_err(anyhow::Error::msg)?;
        let pending = sessions.close_intents().await;
        anyhow::ensure!(
            pending.len() == 1 && pending[0].request_id == first,
            "the unanswered close is not kept on disk with its request id: {pending:?}"
        );
        *owner.workspace_service.transaction_probe.write() = None;
        drop(release);

        let devices = fixture.host_state.auth_manager.list_devices();
        let outcome_of = |request: &str| {
            devices.iter().find_map(|device| {
                owner
                    .workspace_service
                    .journal
                    .reconcile(&device.id, request)
                    .ok()
                    .flatten()
            })
        };
        let executed = outcome_of(&first)
            .filter(|record| record.completed_at.is_some())
            .ok_or_else(|| anyhow::anyhow!("the close is not journaled as run"))?;
        anyhow::ensure!(
            !fixture
                .host
                .terminal_service()
                .list_sessions()
                .contains(&remote),
            "the owner's session outlived its journaled close"
        );
        drop(sessions);
        drop(desktop);

        let desktop = desktop_daemon(&fixture, root.path());
        let sessions = desktop.session_service();
        // A journaled id is answered from the journal and never reaches the close hook.
        let (replays, mut replayed_ids) = tokio::sync::mpsc::unbounded_channel();
        *owner.workspace_service.transaction_probe.write() = Some(Arc::new(move |phase: &str| {
            if let Some(id) = phase.strip_prefix("sessionReplayed:") {
                let _ = replays.send(id.to_owned());
            }
        }));
        let (ran_again, ()) =
            answer_until(&mut held, Ok(()), sessions.flush_close_intents()).await?;
        *owner.workspace_service.transaction_probe.write() = None;
        let second: Vec<String> = std::iter::from_fn(|| replayed_ids.try_recv().ok()).collect();

        anyhow::ensure!(
            second == [first.clone()],
            "the restarted daemon did not resend the same id once: {second:?}"
        );
        anyhow::ensure!(
            ran_again.is_empty(),
            "the owner ran the resent close instead of replaying it: {ran_again:?}"
        );
        anyhow::ensure!(
            sessions.close_intents().await.is_empty(),
            "the replayed answer did not clear the intent"
        );
        let replayed = outcome_of(&first).ok_or_else(|| anyhow::anyhow!("record gone"))?;
        anyhow::ensure!(
            (replayed.status, replayed.completed_at) == (executed.status, executed.completed_at),
            "the close ran again"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_refused_close_drops_its_intent_and_keeps_the_owner_session() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let stored = sessions
            .put_layout_for("ws", None, 0, vec![leaf_tab("t", &local)])
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        let parked = tokio::spawn({
            let sessions = sessions.clone();
            async move {
                sessions
                    .wait_layout_for("ws", None, stored.revision, Duration::from_secs(60))
                    .await
            }
        });
        for device in fixture.host_state.auth_manager.list_devices() {
            fixture
                .host_state
                .auth_manager
                .revoke_device(&device.id)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        }

        let closed = desktop.session_service().close_with(&local, true).await;

        anyhow::ensure!(closed.is_err(), "the owner refused: {closed:?}");
        anyhow::ensure!(sessions.close_intents().await.is_empty());
        let woken = tokio::time::timeout(Duration::from_secs(30), parked).await??;
        anyhow::ensure!(woken.revision > stored.revision);
        anyhow::ensure!(woken.tabs.len() == 1, "the pane is served again");
        anyhow::ensure!(fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A way a layout document changes on a daemon.
#[derive(Debug, Clone, Copy)]
enum LayoutWrite {
    Put,
    StalePut,
    PaneRemoval,
    Forget,
    SshCopy,
    SameSshCopy,
    RefusedClose,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_layout_write_is_announced_once_per_changed_document() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let (local, _) = pane_on(
            &desktop,
            &fixture.paired_service,
            &fixture.host_state,
            host,
            root.path(),
        )
        .await?;
        let sessions = desktop.session_service();
        for (workspace_id, key, tabs) in [
            ("ws", None, vec![leaf_tab("t", &local)]),
            ("ws", Some("main"), vec![leaf_tab("t", "gone")]),
            ("ws", Some("wt:other"), vec![leaf_tab("t", "gone")]),
            ("old", None, vec![]),
            ("old", Some("main"), vec![]),
        ] {
            sessions
                .put_layout_for(workspace_id, key, 0, tabs)
                .await
                .map_err(|error| anyhow::anyhow!("seed: {error:?}"))?;
        }
        fixture
            .host
            .session_service()
            .put_layout_for(&remote_id, None, 0, Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let mut news = LayoutNews::of(sessions);
        news.heard(sessions).await;

        for (write, changed) in [
            (LayoutWrite::Put, vec![("ws", None, 2)]),
            (LayoutWrite::StalePut, vec![]),
            (
                LayoutWrite::PaneRemoval,
                vec![("ws", Some("main"), 2), ("ws", Some("wt:other"), 2)],
            ),
            (
                LayoutWrite::Forget,
                vec![("old", None, 0), ("old", Some("main"), 0)],
            ),
            (LayoutWrite::SshCopy, vec![(ssh_id.as_str(), None, 1)]),
            (LayoutWrite::SameSshCopy, vec![]),
            (LayoutWrite::RefusedClose, vec![("ws", None, 3)]),
        ] {
            match write {
                LayoutWrite::Put => {
                    let mut tab = leaf_tab("t", &local);
                    tab.label = "renamed".into();
                    let put = sessions.put_layout_for("ws", None, 1, vec![tab]).await;
                    anyhow::ensure!(put.is_ok(), "{put:?}");
                }
                LayoutWrite::StalePut => {
                    let put = sessions.put_layout_for("ws", None, 1, vec![]).await;
                    anyhow::ensure!(put.is_err(), "{put:?}");
                }
                LayoutWrite::PaneRemoval => {
                    anyhow::ensure!(sessions.remove_panes_of(vec!["gone".into()]).await);
                }
                LayoutWrite::Forget => {
                    let forgotten = sessions.forget_layout("old").await;
                    anyhow::ensure!(forgotten.is_ok(), "{forgotten:?}");
                }
                LayoutWrite::SshCopy | LayoutWrite::SameSshCopy => {
                    let copy = sessions.read_layout(&ssh_id, None).await;
                    anyhow::ensure!(copy.is_some(), "a linked machine");
                }
                LayoutWrite::RefusedClose => {
                    for device in fixture.host_state.auth_manager.list_devices() {
                        fixture
                            .host_state
                            .auth_manager
                            .revoke_device(&device.id)
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                    }
                    let closed = sessions.close_with(&local, true).await;
                    anyhow::ensure!(closed.is_err(), "the owner refused: {closed:?}");
                    // The pane is shown again in a task of its own.
                    let bound = Duration::from_secs(30);
                    sessions.wait_layout_for("ws", None, 2, bound).await;
                }
            }
            for (workspace_id, key, revision) in &changed {
                assert_eq!(
                    sessions.layout_for(workspace_id, *key).revision,
                    *revision,
                    "{write:?}"
                );
            }
            // The saved close hides the pane before the owner refuses it.
            let hidden = matches!(write, LayoutWrite::RefusedClose).then(LayoutNews::read_again);
            let changed: Vec<_> = hidden
                .into_iter()
                .chain(changed.into_iter().map(|(workspace_id, key, revision)| {
                    LayoutNews::change(workspace_id, key, revision)
                }))
                .collect();
            assert_eq!(news.heard(sessions).await, changed, "{write:?}");
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_saved_close_hides_its_layout_pane_from_views_before_the_owner_answers() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service().clone();
        sessions
            .put_layout_for("ws", None, 0, vec![leaf_tab("t", &local)])
            .await
            .map_err(|error| anyhow::anyhow!("seed: {error:?}"))?;
        let mut news = LayoutNews::of(&sessions);
        news.heard(&sessions).await;

        let intents = sessions.close_intents_path();
        std::fs::create_dir(&intents)?;
        let unsaved = sessions.close_with(&local, true).await;
        anyhow::ensure!(unsaved.is_err(), "the intent was not saved: {unsaved:?}");
        assert!(news.heard(&sessions).await.is_empty(), "nothing was saved");
        std::fs::remove_dir(&intents)?;

        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let closing = tokio::spawn({
            let sessions = sessions.clone();
            async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (_, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        assert_eq!(news.heard(&sessions).await, [LayoutNews::read_again()]);

        let _ = reply.send(Ok(()));
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await??
            .map_err(anyhow::Error::msg)?;
        // A send that outlives the user's answer still settles before the gate opens.
        let host = fixture
            .paired_service
            .list()
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .remove(0);
        sessions.close_send_finished_for_test(&host.host_id).await;
        assert_eq!(
            news.heard(&sessions).await,
            [LayoutNews::change("ws", None, 2)]
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_refused_close_of_a_pane_in_no_stored_layout_is_announced_as_read_again() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        for device in fixture.host_state.auth_manager.list_devices() {
            fixture
                .host_state
                .auth_manager
                .revoke_device(&device.id)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        }
        let mut news = LayoutNews::of(sessions);
        news.heard(sessions).await;
        let mut window = sessions.remote_event_tx.subscribe();

        let closed = sessions.close_with(&local, true).await;

        anyhow::ensure!(closed.is_err(), "the owner refused: {closed:?}");
        // Hidden when the close was saved, shown again by a task of its own.
        for change in ["hidden", "shown again"] {
            tokio::time::timeout(Duration::from_secs(30), async {
                while window.recv().await?.event != "workspace_layout_changed" {}
                Ok::<_, tokio::sync::broadcast::error::RecvError>(())
            })
            .await
            .map_err(|_| anyhow::anyhow!("not announced: {change}"))??;
        }
        assert_eq!(
            news.heard(sessions).await,
            [LayoutNews::read_again(), LayoutNews::read_again()]
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

fn leaf_tab(id: &str, session: &str) -> m::SharedTab {
    m::SharedTab {
        id: id.into(),
        kind: "terminal".into(),
        label: id.into(),
        pinned: false,
        custom_label: None,
        unpinned: false,
        content: None,
        pane_tree: Some(m::SharedPane::Leaf {
            leaf_id: format!("leaf-{id}"),
            backend_session_id: session.into(),
            pane_kind: None,
            browser_id: None,
            url: None,
            file_rel_path: None,
            dag_run_id: None,
            host_id: None,
            agent_type: None,
            provider_session: None,
        }),
    }
}

#[tokio::test]
async fn a_host_that_reconnects_without_an_inventory_event_gets_the_close() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;
        let (contacts, heard) = tokio::sync::watch::channel(0_u64);
        sessions.spawn_close_intent_sender_for_test(heard);

        set_host_online(&fixture, true).await?;
        tokio::time::timeout(Duration::from_secs(60), async {
            // Only contact with the host is announced; no inventory event is.
            contacts.send_modify(|count| *count += 1);
            while !sessions.close_intents().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| {
            // What the last resend met, and whether the host was back on its relay.
            let host_id = desktop
                .terminal_service()
                .paired()
                .descriptor(&local)
                .map(|descriptor| descriptor.host_id)
                .unwrap_or_default();
            anyhow::anyhow!(
                "still pending; last send left it because of {:?}; host relay published: {}",
                sessions.unanswered_close_for_test(&host_id),
                fixture.host_state.relay_client.read().is_some()
            )
        })?;
        anyhow::ensure!(!fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn an_edit_made_while_a_close_is_pending_keeps_the_hidden_leaf() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let other = uuid::Uuid::new_v4().to_string();
        let stored = sessions
            .put_layout_for(
                "ws",
                None,
                0,
                vec![leaf_tab("closing", &local), leaf_tab("kept", &other)],
            )
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;

        // The view no longer sees the closed pane, so its save omits it.
        let mut edited = leaf_tab("kept", &other);
        edited.label = "renamed".into();
        sessions
            .put_layout_for("ws", None, stored.revision, vec![edited])
            .await
            .map_err(|_| anyhow::anyhow!("edit"))?;

        let on_disk = sessions.layout_for("ws", None);
        let ids: Vec<&str> = on_disk.tabs.iter().map(|tab| tab.id.as_str()).collect();
        anyhow::ensure!(ids == ["closing", "kept"], "{ids:?}");
        anyhow::ensure!(on_disk.tabs[1].label == "renamed");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn removing_the_host_drops_its_pending_close() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;
        let host = fixture
            .paired_service
            .list()
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .remove(0);

        fixture
            .paired_service
            .forget(host.host_id, host.generation)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        sessions.flush_close_intents().await;

        anyhow::ensure!(sessions.close_intents().await.is_empty());
        anyhow::ensure!(desktop
            .terminal_service()
            .paired()
            .descriptor(&local)
            .is_none());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Answers every held close with `answer` until `closing` finishes; returns their request ids.
async fn answer_until<T>(
    held: &mut tokio::sync::mpsc::UnboundedReceiver<crate::daemon::session_service::HeldClose>,
    answer: Result<(), String>,
    closing: impl std::future::Future<Output = T>,
) -> anyhow::Result<(Vec<String>, T)> {
    tokio::pin!(closing);
    let mut seen = Vec::new();
    let done = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            tokio::select! {
                biased;
                Some((request, reply)) = held.recv() => {
                    seen.push(request);
                    let _ = reply.send(answer.clone());
                }
                done = &mut closing => return done,
            }
        }
    })
    .await?;
    Ok((seen, done))
}

#[tokio::test]
async fn a_close_racing_a_flush_reaches_the_owner_once() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service().clone();
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let close = |sessions: Arc<crate::daemon::session_service::DaemonSessionService>| {
            let local = local.clone();
            tokio::spawn(async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            })
        };
        let first = close(sessions.clone());
        let (_, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        let host_id = sessions.close_intents().await.remove(0).host_id;

        let again = close(sessions.clone());
        let flush = tokio::spawn({
            let sessions = sessions.clone();
            async move { sessions.flush_close_intents().await }
        });
        // The first sender and the flush with its send wait on the host; the repeated close
        // waits for the pane, or has already joined them.
        tokio::time::timeout(Duration::from_secs(30), async {
            while sessions.close_senders_for_test(&host_id) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let _ = reply.send(Ok(()));

        let (more, done) = answer_until(&mut held, Ok(()), async {
            (first.await, again.await, flush.await)
        })
        .await?;
        done.0?.map_err(anyhow::Error::msg)?;
        done.1?.map_err(anyhow::Error::msg)?;
        done.2?;
        anyhow::ensure!(more.is_empty(), "sent again: {more:?}");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_retry_after_an_unreachable_answer_reuses_the_request_id() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();

        let (first, closed) = answer_until(
            &mut held,
            Err("HOST_UNAVAILABLE".into()),
            sessions.close_with(&local, true),
        )
        .await?;
        closed.map_err(|error| anyhow::anyhow!("close: {error}"))?;
        anyhow::ensure!(!first.is_empty());
        anyhow::ensure!(sessions.close_intents().await.len() == 1);

        let (second, ()) = answer_until(&mut held, Ok(()), sessions.flush_close_intents()).await?;
        anyhow::ensure!(second.len() == 1, "{second:?}");
        anyhow::ensure!(first.iter().all(|request| request == &second[0]));
        anyhow::ensure!(sessions.close_intents().await.is_empty());

        let (third, ()) = answer_until(&mut held, Ok(()), sessions.flush_close_intents()).await?;
        anyhow::ensure!(
            third.is_empty(),
            "an answered close was sent again: {third:?}"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_host_that_does_not_answer_does_not_delay_a_close_on_another() {
    let root = tempfile::tempdir().unwrap();
    let other_root = tempfile::tempdir().unwrap();
    let slow = Fixture::new(root.path()).await.unwrap();
    let other = Fixture::new(other_root.path()).await.unwrap();
    let outcome = async {
        let (desktop, slow_pane, _) = pane_on_host(&slow, root.path()).await?;
        let other_host = crate::paired_host::test_e2e_relay::pair_gateway(
            &slow.paired_service,
            &other.host_state,
            &other.origin,
        )
        .await?;
        let (other_pane, _) = pane_on(
            &desktop,
            &slow.paired_service,
            &other.host_state,
            other_host,
            other_root.path(),
        )
        .await?;
        let sessions = desktop.session_service().clone();
        let mut held = slow.host.session_service().hold_machine_closes_for_test();
        let stuck = tokio::spawn({
            let sessions = sessions.clone();
            async move {
                sessions
                    .close_with(&slow_pane, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (_, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;

        tokio::time::timeout(
            Duration::from_secs(30),
            sessions.close_with(&other_pane, true),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("close: {error}"))?;
        anyhow::ensure!(
            sessions.close_intents().await.len() == 1,
            "only the slow one waits"
        );

        let _ = reply.send(Ok(()));
        let (_, stuck) = answer_until(&mut held, Ok(()), stuck).await?;
        stuck?.map_err(anyhow::Error::msg)?;
        Ok::<_, anyhow::Error>(())
    }
    .await;

    slow.close().await;
    other.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_corrupt_intent_file_is_set_aside_and_an_unreadable_one_refuses_the_close() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;
        let path = sessions.close_intents_path();
        std::fs::write(&path, b"{")?;

        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("close over a corrupt file: {error}"))?;
        anyhow::ensure!(sessions.close_intents().await.len() == 1);
        let kept = std::fs::read_dir(path.parent().expect("parent"))?
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".json.corrupt-")
            });
        anyhow::ensure!(kept);

        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        anyhow::ensure!(sessions.close_with(&local, true).await.is_err());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A read would set the damaged file aside.
#[tokio::test]
async fn a_list_of_this_machines_own_panes_does_not_read_the_pending_closes() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let desktop = desktop_daemon(&fixture, root.path());
        let sessions = desktop.session_service();
        let project = std::fs::canonicalize(root.path())?.join("local-project");
        std::fs::create_dir_all(&project)?;
        desktop
            .handle_register_workspace("local", project.to_str().expect("utf-8 path"))
            .map_err(anyhow::Error::msg)?;
        let own = sessions
            .handle_spawn_requested(
                "own-pane",
                "local",
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                None,
                None,
            )
            .await
            .map_err(|error| anyhow::anyhow!("new terminal: {error:?}"))?;
        let path = sessions.close_intents_path();
        std::fs::create_dir_all(path.parent().expect("parent"))?;
        std::fs::write(&path, b"{")?;

        let listed =
            crate::remote::backend::RemoteSessionBackend::list_sessions(sessions.as_ref()).await;
        anyhow::ensure!(listed == [own], "{listed:?}");
        anyhow::ensure!(std::fs::read(&path)? == b"{");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_close_the_owner_lost_the_outcome_of_is_sent_again_under_a_new_id() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let device = fixture.host_state.auth_manager.list_devices()[0].id.clone();
        let closing = tokio::spawn({
            let (sessions, local) = (sessions.clone(), local.clone());
            async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (lost, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        fixture
            .host
            .session_service()
            .leave_outcome_unknown_for_test(&device, &lost);
        let _ = reply.send(Err("HOST_UNAVAILABLE".into()));

        let (mut later, ()) = answer_until(&mut held, Ok(()), async {
            closing.await.ok();
            while !sessions.close_intents().await.is_empty() {
                sessions.flush_close_intents().await;
                tokio::task::yield_now().await;
            }
        })
        .await?;
        later.dedup();
        anyhow::ensure!(later.len() == 1 && later[0] != lost, "{later:?}");
        anyhow::ensure!(!fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The owner stopped after journaling a close and before marking the pane, then restored it: the
/// close names a session its list no longer has, under a request whose outcome is unknown.
/// `with_target` is whether the saved close still names the terminal.
async fn close_of_a_pane_restored_under_another_id(with_target: bool) {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let owner = fixture.host.session_service();
        let mut held = owner.hold_machine_closes_for_test();
        let device = fixture.host_state.auth_manager.list_devices()[0].id.clone();
        let closing = tokio::spawn({
            let (sessions, local) = (sessions.clone(), local.clone());
            async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (request, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        let _ = reply.send(Err("HOST_UNAVAILABLE".into()));
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await??
            .map_err(anyhow::Error::msg)?;

        // Make the live session the replacement of the one the saved close names.
        let lost = uuid::Uuid::new_v4().to_string();
        // Recovery points every earlier id straight at the current one, however often the pane
        // was restored, and the current row names only the one before it.
        let mut replaced = owner
            .pane_records
            .get(&remote)
            .ok_or_else(|| anyhow::anyhow!("the owner has no record of the pane"))?;
        replaced.session_id = lost.clone();
        replaced.state = crate::daemon::pane_continuity::store::PaneState::Restoring;
        replaced.replacement_id = Some(remote.clone());
        owner.pane_records.stage(replaced);
        // A restore says so on the pane it made; that is what a close may follow.
        let mut restored = owner
            .pane_records
            .get(&remote)
            .ok_or_else(|| anyhow::anyhow!("the owner has no record of the pane"))?;
        restored.recovered_from = Some(lost.clone());
        owner.pane_records.stage(restored);
        let listing = owner
            .machine_sessions_routed(crate::scoped_contracts::Epoch(1))
            .await
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            listing
                .sessions
                .iter()
                .all(|row| row.target.session_id != lost),
            "the owner still lists the replaced id"
        );
        let path = sessions.close_intents_path();
        let saved = std::fs::read_to_string(&path)?;
        anyhow::ensure!(saved.contains(&remote), "the close was not saved: {saved}");
        let mut saved = saved.replace(&remote, &lost);
        if !with_target {
            // A close that never learned the terminal looks it up in the list.
            let mut file: serde_json::Value = serde_json::from_str(&saved)?;
            forget_targets(&mut file);
            saved = file.to_string();
        }
        std::fs::write(&path, saved)?;
        if with_target {
            owner.leave_outcome_unknown_for_test(&device, &request);
        }

        let (mut sent, ()) = answer_until(&mut held, Ok(()), async {
            while !sessions.close_intents().await.is_empty() {
                sessions.flush_close_intents().await;
                tokio::task::yield_now().await;
            }
        })
        .await?;
        sent.dedup();

        anyhow::ensure!(sent.len() == 1, "the close was not sent once: {sent:?}");
        anyhow::ensure!(
            !fixture
                .host
                .terminal_service()
                .list_sessions()
                .contains(&remote),
            "the pane the user closed is still running"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

fn forget_targets(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove("target");
            map.values_mut().for_each(forget_targets);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(forget_targets),
        _ => {}
    }
}

#[tokio::test]
async fn a_close_the_owner_journaled_but_never_marked_ends_the_restored_pane() {
    close_of_a_pane_restored_under_another_id(true).await;
}

#[tokio::test]
async fn a_close_without_a_terminal_ends_the_pane_that_replaced_it() {
    close_of_a_pane_restored_under_another_id(false).await;
}

/// Sends the daemon's own `Close` through its request dispatcher.
async fn send_close(server: &Arc<DaemonServer>, session_id: &str) -> anyhow::Result<()> {
    let response = send_request(
        server,
        DaemonRequest::Close {
            session_id: session_id.to_string(),
            purpose: Default::default(),
            remove_panes: true,
        },
    )
    .await?;
    anyhow::ensure!(
        matches!(response, DaemonResponse::CloseOk),
        "the close was answered {response:?}"
    );
    Ok(())
}

async fn send_request(
    server: &Arc<DaemonServer>,
    request: DaemonRequest,
) -> anyhow::Result<DaemonResponse> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
    let mut frame = serde_json::to_value(request)?;
    if let (Some(token), serde_json::Value::Object(map)) = (server.transport_token(), &mut frame) {
        map.insert("token".into(), token.into());
    }
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let serving = tokio::spawn(Arc::clone(server).handle_client(server_side));
    let (read_half, mut write_half) = tokio::io::split(client);
    write_half
        .write_all(format!("{frame}\n").as_bytes())
        .await?;
    let mut line = String::new();
    let mut reader = tokio::io::BufReader::new(read_half);
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line)).await??;
    // Its task holds the server, which the caller may be about to replace.
    serving.abort();
    let _ = serving.await;
    Ok(serde_json::from_str(line.trim())?)
}

#[tokio::test]
async fn closing_a_pane_pointed_at_a_live_session_leaves_that_session_running() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (_desktop, _local, remote) = pane_on_host(&fixture, root.path()).await?;
        let owner = fixture.host.session_service();
        let waiting = uuid::Uuid::new_v4().to_string();
        owner
            .put_layout_for(
                "ws",
                None,
                0,
                vec![leaf_tab("a", &waiting), leaf_tab("b", &remote)],
            )
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        // Recovery found the conversation running in `remote` and only pointed the pane at it.
        let mut pointed = owner
            .pane_records
            .get(&remote)
            .ok_or_else(|| anyhow::anyhow!("the owner has no record of the pane"))?;
        pointed.session_id = waiting.clone();
        pointed.state = crate::daemon::pane_continuity::store::PaneState::Restoring;
        pointed.replacement_id = Some(remote.clone());
        pointed.processes.clear();
        owner.pane_records.stage(pointed);

        send_close(&fixture.host, &waiting).await?;

        anyhow::ensure!(
            fixture
                .host
                .terminal_service()
                .list_sessions()
                .contains(&remote),
            "the session the user did not close was ended"
        );
        let closed = owner.pane_records.get(&waiting).map(|record| record.state);
        anyhow::ensure!(
            closed == Some(crate::daemon::pane_continuity::store::PaneState::Closed),
            "the closed pane's record is {closed:?}"
        );
        let tabs = owner.layout_for("ws", None).tabs;
        anyhow::ensure!(
            tabs.len() == 1 && tabs[0] == leaf_tab("b", &remote),
            "the layout is {tabs:?}"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_restore_that_finishes_during_a_close_leaves_no_process() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (_desktop, _local, remote) = pane_on_host(&fixture, root.path()).await?;
        let owner = fixture.host.session_service();
        let waiting = uuid::Uuid::new_v4().to_string();
        let mut restored = owner
            .pane_records
            .get(&remote)
            .ok_or_else(|| anyhow::anyhow!("the owner has no record of the pane"))?;
        restored.session_id = waiting.clone();
        restored.state = crate::daemon::pane_continuity::store::PaneState::Restoring;
        restored.processes.clear();
        owner.pane_records.stage(restored.clone());

        // The restore registers its PTY after the close has found no session.
        let terminals = Arc::clone(fixture.host.terminal_service());
        let late = waiting.clone();
        let directory = root.path().to_path_buf();
        let output = Arc::new(parking_lot::Mutex::new(None));
        let kept = Arc::clone(&output);
        *owner.workspace_service.transaction_probe.write() = Some(Arc::new(move |phase: &str| {
            if phase == "paneClosedAbsent" {
                let shell = crate::terminal::shell::resolve_shell_command(None);
                let context = crate::terminal::pty::ResolvedSpawnContext {
                    root: directory.clone(),
                    cwd: directory.clone(),
                    managed_workspace_id: None,
                };
                *kept.lock() =
                    Some(terminals.spawn_resolved_with_id(late.clone(), shell, 80, 24, context));
            }
        }));
        let sent = send_close(&fixture.host, &waiting).await;
        *owner.workspace_service.transaction_probe.write() = None;
        sent?;
        anyhow::ensure!(
            matches!(&*output.lock(), Some(Ok(_))),
            "the late restore did not start a process"
        );
        anyhow::ensure!(
            !fixture
                .host
                .terminal_service()
                .list_sessions()
                .contains(&waiting),
            "the restored process runs on after the close"
        );

        // A restore that stages its record only now still sees the close.
        owner.pane_records.stage(restored);
        anyhow::ensure!(
            owner.pane_records.restore_cancelled(&waiting),
            "the staged record reopened the closed pane"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_close_answered_but_not_cleaned_up_is_finished_by_the_next_daemon() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service().clone();
        sessions
            .put_layout_for("ws", None, 0, vec![leaf_tab("t", &local)])
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let closing = tokio::spawn({
            let (sessions, local) = (sessions.clone(), local.clone());
            async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (first, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        // Handed over before the answer arrives: this daemon may no longer clean up.
        sessions.pane_continuity.set_writes_closed(true);
        let _ = reply.send(Ok(()));
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await??
            .map_err(anyhow::Error::msg)?;
        let pending = sessions.close_intents().await;
        anyhow::ensure!(
            pending.len() == 1 && pending[0].request_id == first,
            "the answered close was dropped before its cleanup: {pending:?}"
        );
        drop(sessions);
        drop(desktop);

        let desktop = desktop_daemon(&fixture, root.path());
        let sessions = desktop.session_service();
        answer_until(&mut held, Ok(()), sessions.flush_close_intents()).await?;
        anyhow::ensure!(
            sessions.close_intents().await.is_empty(),
            "the successor did not finish the close"
        );
        let tabs = sessions.layout_for("ws", None).tabs;
        anyhow::ensure!(tabs.is_empty(), "the closed leaf is left: {tabs:?}");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_close_its_owner_has_not_answered_holds_no_spawn_lock() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service().clone();
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let mut closing = tokio::spawn({
            let (sessions, local) = (sessions.clone(), local.clone());
            async move {
                let request = uuid::Uuid::new_v4().to_string();
                sessions
                    .close_machine(crate::daemon::session_service::MachineClose {
                        device: "phone",
                        request: &request,
                        digest: "digest",
                        id: &local,
                        expected_epoch: crate::scoped_contracts::Epoch(1),
                        remove_panes: true,
                        check: Arc::new(|| Ok(())),
                    })
                    .await
            }
        });
        let (_, reply) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                asked = held.recv() => asked.ok_or_else(|| anyhow::anyhow!("hook closed")),
                ended = &mut closing => {
                    Err(anyhow::anyhow!("the close ended without asking its owner: {ended:?}"))
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the close never reached its owner"))??;

        // The other host is still silent here.
        let free = sessions.spawn_lock.try_lock().is_ok();
        let _ = reply.send(Ok(()));
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await
            .map_err(|_| anyhow::anyhow!("the answered close never ended"))??
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(free, "a spawn waits for the other host's answer");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_retryable_refusal_keeps_the_close_pending() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let (_, closed) = answer_until(
            &mut held,
            Err("HANDOVER_BUSY: handover is committing".into()),
            sessions.close_with(&local, true),
        )
        .await?;
        closed.map_err(|error| anyhow::anyhow!("close: {error}"))?;
        anyhow::ensure!(sessions.close_intents().await.len() == 1);
        anyhow::ensure!(fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A view that put another pane into a tab of which it saw nothing did not take its pin away.
#[tokio::test]
async fn a_tab_whose_panes_are_all_hidden_keeps_its_pin() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let other = uuid::Uuid::new_v4().to_string();
        let mut pinned = leaf_tab("shared", &local);
        pinned.pinned = true;
        let stored = sessions
            .put_layout_for("ws", None, 0, vec![pinned])
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;

        let saved = sessions
            .put_layout_for(
                "ws",
                None,
                stored.revision,
                vec![leaf_tab("shared", &other)],
            )
            .await
            .map_err(|_| anyhow::anyhow!("edit"))?;
        anyhow::ensure!(saved.tabs.len() == 1 && saved.tabs[0].pinned);

        // A view that sees the tab can take the pin away.
        sessions
            .put_layout_for("ws", None, saved.revision, vec![leaf_tab("shared", &other)])
            .await
            .map_err(|_| anyhow::anyhow!("unpin"))?;
        anyhow::ensure!(!sessions.layout_for("ws", None).tabs[0].pinned);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// One that took the pin off before its panes were hidden says so.
#[tokio::test]
async fn a_tab_whose_panes_are_all_hidden_loses_a_pin_that_was_taken_off() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let mut pinned = leaf_tab("shared", &local);
        pinned.pinned = true;
        let stored = sessions
            .put_layout_for("ws", None, 0, vec![pinned])
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;

        let mut unpinned = leaf_tab("shared", &uuid::Uuid::new_v4().to_string());
        unpinned.unpinned = true;
        let saved = sessions
            .put_layout_for("ws", None, stored.revision, vec![unpinned])
            .await
            .map_err(|_| anyhow::anyhow!("edit"))?;
        anyhow::ensure!(saved.tabs.len() == 1 && !saved.tabs[0].pinned);
        anyhow::ensure!(saved.tabs[0].unpinned);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_dropped_tab_keeps_its_hidden_leaf_as_its_own_tab() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let _ = remote;
        let other = uuid::Uuid::new_v4().to_string();
        let mut both = leaf_tab("split", &local);
        both.pane_tree = Some(m::SharedPane::Split {
            direction: m::SharedPaneDirection::Vertical,
            ratio: 0.5,
            first: Box::new(both.pane_tree.take().expect("leaf")),
            second: Box::new(leaf_tab("other", &other).pane_tree.expect("leaf")),
        });
        let stored = sessions
            .put_layout_for("ws", None, 0, vec![both])
            .await
            .map_err(|_| anyhow::anyhow!("seed"))?;
        set_host_online(&fixture, false).await?;
        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("offline close: {error}"))?;

        sessions
            .put_layout_for("ws", None, stored.revision, Vec::new())
            .await
            .map_err(|_| anyhow::anyhow!("edit"))?;

        let on_disk = sessions.layout_for("ws", None);
        anyhow::ensure!(on_disk.tabs.len() == 1);
        anyhow::ensure!(on_disk.tabs[0].pane_tree == leaf_tab("split", &local).pane_tree);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The target has restored the pane under a new id that this desktop has not rebound, and
/// refuses its close: showing the pane again reads the layout, which rebinds that same pane.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_close_of_a_restored_ssh_pane_returns_and_frees_its_locks() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let store = root.path().join("descriptors.json");
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let host = fixture
            .paired_service
            .list()
            .await
            .map_err(|error| anyhow::anyhow!("list: {}", error.code))?
            .remove(0);
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("first"), &workspace);
        let lost = pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&pane.old)
            .expect("descriptor");
        let terminal = desktop.terminal_service();
        let old = terminal
            .paired()
            .install(
                Proxy::new(lost, terminal.output_hub().clone())
                    .map_err(|error| anyhow::anyhow!("proxy: {error:?}"))?,
            )
            .map_err(anyhow::Error::msg)?;
        let sessions = desktop.session_service();
        sessions.record_ssh_paired_pane_for_test(&old, &ssh_id);
        fixture
            .host
            .session_service()
            .put_layout_for(
                &pane.workspace_id,
                None,
                // The target's own restore has already written this document.
                fixture
                    .host
                    .session_service()
                    .layout_for(&pane.workspace_id, None)
                    .revision,
                one_leaf(&pane.restored.target.session_id),
            )
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();

        let (_, closed) = answer_until(
            &mut held,
            Err("PERMISSION_DENIED".into()),
            sessions.close_with(&old, true),
        )
        .await?;
        anyhow::ensure!(closed.is_err(), "{closed:?}");
        // With the pane lock held across the read, the rebind waits for it while holding the
        // spawn lock, and neither of these returns.
        let shown =
            tokio::time::timeout(Duration::from_secs(30), sessions.read_layout(&ssh_id, None))
                .await?
                .expect("a linked machine");
        anyhow::ensure!(leaf_session(&shown) != old, "the pane was not rebound");
        let local = std::fs::canonicalize(root.path())?.join("local-project");
        std::fs::create_dir_all(&local)?;
        desktop
            .handle_register_workspace("local", local.to_str().expect("utf-8 path"))
            .map_err(anyhow::Error::msg)?;
        tokio::time::timeout(
            Duration::from_secs(30),
            sessions.handle_spawn_requested(
                "after-refusal",
                "local",
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                None,
                None,
            ),
        )
        .await?
        .map_err(|error| anyhow::anyhow!("new terminal: {error:?}"))?;
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The retry timer doubles up to its bound while intents remain, runs only then, and a host
/// contact starts it over.
#[tokio::test(start_paused = true)]
async fn pending_closes_are_retried_with_a_bounded_backoff() {
    use crate::daemon::paired_close::{next_attempt, RETRY_MAX, RETRY_MIN};
    let (contacts, mut heard) = tokio::sync::watch::channel(0_u64);
    let (_hosts, mut changed) = tokio::sync::watch::channel(0_u64);
    let pending = tokio::sync::Notify::new();
    let mut delay = RETRY_MIN;

    for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
        let started = tokio::time::Instant::now();
        assert!(next_attempt(&mut delay, true, &mut heard, &mut changed, &pending).await);
        assert_eq!(started.elapsed(), Duration::from_secs(seconds));
    }
    contacts.send_modify(|count| *count += 1);
    assert!(next_attempt(&mut delay, true, &mut heard, &mut changed, &pending).await);
    assert_eq!(delay, RETRY_MIN);
    let idle = tokio::time::timeout(
        RETRY_MAX * 10,
        next_attempt(&mut delay, false, &mut heard, &mut changed, &pending),
    )
    .await;
    assert!(idle.is_err(), "a timer ran with nothing pending");
}
#[tokio::test]
async fn a_close_is_delivered_while_the_offline_pause_is_still_running() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, remote) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service();
        let descriptor = desktop
            .terminal_service()
            .paired()
            .descriptor(&local)
            .ok_or_else(|| anyhow::anyhow!("descriptor"))?;
        crate::paired_host::secure_http::pause_machine_for_test(
            &fixture.origin,
            &descriptor.host_id,
            &descriptor.target.machine_id,
            Duration::from_secs(3600),
        );

        sessions
            .close_with(&local, true)
            .await
            .map_err(|error| anyhow::anyhow!("close: {error}"))?;
        // A slow owner is still being told after the user was answered. A send that the pause had
        // held back would end unanswered and leave the intent.
        tokio::time::timeout(
            Duration::from_secs(60),
            sessions.close_send_finished_for_test(&descriptor.host_id),
        )
        .await?;

        let left = sessions.close_intents().await;
        anyhow::ensure!(
            left.is_empty(),
            "pending after {:?}: {left:?}",
            sessions.unanswered_close_for_test(&descriptor.host_id)
        );
        anyhow::ensure!(!fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test]
async fn a_send_that_never_answers_does_not_block_the_next_one() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, local, _) = pane_on_host(&fixture, root.path()).await?;
        let sessions = desktop.session_service().clone();
        let mut held = fixture
            .host
            .session_service()
            .hold_machine_closes_for_test();
        let closing = tokio::spawn({
            let sessions = sessions.clone();
            async move {
                sessions
                    .close_with(&local, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        // Kept and never answered: the owner is silent on this request.
        let (first, _silent) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        let host_id = sessions.close_intents().await.remove(0).host_id;

        sessions.expire_close_send_for_test(&host_id);
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await??
            .map_err(anyhow::Error::msg)?;
        let (second, ()) = answer_until(&mut held, Ok(()), sessions.flush_close_intents()).await?;

        anyhow::ensure!(second == [first], "{second:?}");
        anyhow::ensure!(sessions.close_intents().await.is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A desktop daemon holding one SSH pane on a session that its target has since replaced with
/// `restored`.
#[cfg(unix)]
struct RestoredPane {
    desktop: DaemonServer,
    old: String,
    restored: m::Session,
    workspace_id: String,
}

#[cfg(unix)]
const RESTORED_PROJECT: &str = "ssh:restored-project";

#[cfg(unix)]
async fn restored_pane(
    fixture: &Fixture,
    root: &Path,
    workspace: &Path,
    store: &Path,
) -> anyhow::Result<RestoredPane> {
    let host = fixture.pair().await?;
    let workspace_id = register_workspace(&fixture.host_state, workspace).await?;
    // The target lost the process of a recorded pane and restores it as its own startup does.
    let target = fixture.host.session_service();
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.args(["-c", "exec sleep 60"]);
    target.set_test_shell_command(command);
    let record = processless_record(
        "lost-pane",
        &workspace_id,
        workspace,
        crate::daemon::pane_continuity::store::PaneState::Running,
        crate::daemon::protocol::PaneContinuityState::None,
    );
    target
        .pane_continuity
        .update_records(move |file| {
            file.records.insert(record.session_id.clone(), record);
            Ok::<_, std::convert::Infallible>(())
        })
        .await??;
    target
        .put_layout_for(&workspace_id, None, 0, one_leaf("lost-pane"))
        .await
        .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
    target.plan_pane_recovery(false, None).await;
    target.settle_pending_restores().await;
    Arc::clone(target).run_pane_restores().await;
    let listed = MachineClient::new()
        .execute(
            &fixture.paired_service,
            OperationRequest {
                host_id: host.host_id.clone(),
                generation: host.generation,
                operation: Operation::Sessions { workspace_id: None },
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("sessions: {error:?}"))?;
    let OperationResult::Sessions(sessions) = listed.result else {
        anyhow::bail!("expected sessions, got {:?}", listed.result);
    };
    let restored = sessions
        .sessions
        .into_iter()
        .find(|row| {
            row.running
                && row
                    .continuity
                    .as_ref()
                    .is_some_and(|c| c.recovered_from.as_deref() == Some("lost-pane"))
        })
        .ok_or_else(|| anyhow::anyhow!("the target did not restore the pane"))?;
    let mut lost = restored.target.clone();
    lost.session_id = "lost-pane".into();

    let desktop_root = root.join("desktop-daemon");
    let mut desktop = DaemonServer::new_with_paths(
        Some(desktop_root.join("config")),
        Some(desktop_root.join("auth")),
    );
    desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
    let terminal = desktop.terminal_service();
    terminal.paired().set_store_path(store.to_path_buf());
    let sessions = desktop.session_service();
    let proxy = Proxy::new(
        Descriptor {
            host_id: host.host_id.clone(),
            generation: host.generation,
            target: lost,
            after_sequence: None,
        },
        terminal.output_hub().clone(),
    )
    .unwrap();
    let old = terminal.paired().install(proxy).unwrap();
    sessions.record_ssh_paired_pane_for_test(&old, RESTORED_PROJECT);
    Ok(RestoredPane {
        desktop,
        old,
        restored,
        workspace_id,
    })
}

#[cfg(unix)]
async fn rebind(pane: &RestoredPane) -> anyhow::Result<String> {
    pane.desktop
        .session_service()
        .rebind_paired_ssh_pane(&pane.old, &pane.restored)
        .await
        .map_err(|error| anyhow::anyhow!("rebind: {}", error.message))
}

fn ssh_target_project(root: &Path) -> std::path::PathBuf {
    let workspace = std::fs::canonicalize(root)
        .unwrap()
        .join("ssh-target-project");
    std::fs::create_dir_all(&workspace).unwrap();
    workspace
}

#[cfg(unix)]
fn stored_descriptor_ids(store: &Path) -> Vec<String> {
    let stored: std::collections::BTreeMap<String, Descriptor> =
        serde_json::from_slice(&std::fs::read(store).unwrap()).unwrap();
    stored.into_keys().collect()
}

/// The target restored a pane under a new session: the desktop's pane moves to it, the stored
/// descriptor names the new target, and a repeated move answers with the same pane.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_moves_an_ssh_pane_to_the_session_its_target_restored() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;

        let current = rebind(&pane).await?;
        let again = rebind(&pane).await?;

        assert_eq!(current, again);
        assert_ne!(current, pane.old);
        assert_eq!(stored_descriptor_ids(&store), vec![current.clone()]);
        let descriptor = pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&current)
            .expect("descriptor of the restored pane");
        assert_eq!(descriptor.target, pane.restored.target);
        assert_eq!(
            pane.desktop.session_service().durable_ssh_panes_for_test(),
            std::collections::BTreeMap::from([(current, RESTORED_PROJECT.to_owned())])
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The new descriptor cannot be written: the pane stays as it was, and the next attempt moves it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_keeps_the_ssh_pane_when_its_new_descriptor_cannot_be_saved() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let sessions = pane.desktop.session_service();
        let terminal = pane.desktop.terminal_service();
        let before = sessions.durable_ssh_panes_for_test();
        terminal.paired().refuse_persist_for_test(true);

        assert!(rebind(&pane).await.is_err());

        assert_eq!(sessions.durable_ssh_panes_for_test(), before);
        assert!(sessions.durable_ssh_aliases_for_test().is_empty());
        assert!(terminal.paired().descriptor(&pane.old).is_some());

        terminal.paired().refuse_persist_for_test(false);
        let current = rebind(&pane).await?;
        assert_eq!(stored_descriptor_ids(&store), vec![current]);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A client that missed the move closes the pane by its old id.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_closes_the_restored_session_through_the_old_pane_id() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let current = rebind(&pane).await?;
        let sessions = pane.desktop.session_service();

        sessions
            .close_for_test(&pane.old)
            .await
            .map_err(|error| anyhow::anyhow!("close: {error}"))?;

        let remaining = fixture.host.terminal_service().list_sessions();
        assert!(
            !remaining.contains(&pane.restored.target.session_id),
            "closing the old id must end the restored PTY: {remaining:?}"
        );
        assert!(sessions.durable_ssh_aliases_for_test().is_empty());
        assert!(sessions.durable_ssh_panes_for_test().is_empty());
        assert!(pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&current)
            .is_none());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A bare close ends a session the target restored and leaves the target's layout alone. A live
/// session the target refuses to close that way keeps the desktop's records.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_bare_close_ends_only_what_the_target_allows() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let current = rebind(&pane).await?;
        let sessions = pane.desktop.session_service();
        let target = fixture.host.session_service();
        let restored = pane.restored.target.session_id.clone();

        // Without its recovery origin the session is one the target's desktop opened.
        let id = restored.clone();
        target
            .pane_continuity
            .update_records(move |file| {
                if let Some(record) = file.records.get_mut(&id) {
                    record.recovered_from = None;
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        let refused = sessions.close_for_test(&current).await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.to_string().contains("SESSION_STILL_RUNNING")),
            "{refused:?}"
        );
        assert!(fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&restored));
        assert!(pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&current)
            .is_some());
        assert!(!sessions.durable_ssh_panes_for_test().is_empty());

        let id = restored.clone();
        target
            .pane_continuity
            .update_records(move |file| {
                if let Some(record) = file.records.get_mut(&id) {
                    record.recovered_from = Some("lost-pane".into());
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        sessions
            .close_for_test(&current)
            .await
            .map_err(|error| anyhow::anyhow!("close: {error}"))?;
        assert!(!fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&restored));
        assert_eq!(
            leaf_session(&target.layout_for(&pane.workspace_id, None)),
            restored
        );
        assert!(sessions.durable_ssh_panes_for_test().is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The status request of a pane whose target session was refused as gone: it follows the
/// restored session, and keeps waiting while the target cannot be asked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_status_request_follows_the_target_or_waits_for_it() {
    use crate::terminal::remote::RemoteConnectionState;
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let mut fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let sessions = pane.desktop.session_service();

        let moved = sessions
            .restored_ssh_pane_status_for_test(&pane.old, "SESSION_NOT_FOUND")
            .await
            .expect("status of a restored pane");
        let replacement = moved.replacement.expect("replacement");
        let descriptor = pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&replacement.session_id)
            .expect("descriptor of the replacement");
        assert_eq!(descriptor.target, pane.restored.target);

        let host_id = descriptor.host_id.clone();
        fixture.tasks.shutdown().await;
        crate::paired_host::secure_http::evict_sessions(&host_id, None);
        crate::paired_host::relay_mux::evict_host(&host_id);
        let waiting = sessions
            .restored_ssh_pane_status_for_test(&replacement.session_id, "SESSION_NOT_FOUND")
            .await
            .expect("status with an unreachable target");
        assert_eq!(waiting.state, RemoteConnectionState::Reconnecting);
        // Another device holds the pane: its refusal, with the holder, stays on screen.
        assert!(sessions
            .restored_ssh_pane_status_for_test(&replacement.session_id, "CONTROL_CONFLICT")
            .await
            .is_none());
        assert!(waiting.failure.is_none());
        assert!(waiting.replacement.is_none());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Removing the project must not fail on a pane the target's own desktop opened: it is detached,
/// and keeps running over there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_an_ssh_project_detaches_a_pane_the_target_opened() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let current = rebind(&pane).await?;
        let sessions = pane.desktop.session_service();
        let running = pane.restored.target.session_id.clone();
        let id = running.clone();
        // Without its recovery origin the session is one the target's desktop opened.
        fixture
            .host
            .session_service()
            .pane_continuity
            .update_records(move |file| {
                if let Some(record) = file.records.get_mut(&id) {
                    record.recovered_from = None;
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;

        sessions
            .handle_unregister_workspace(RESTORED_PROJECT)
            .await
            .map_err(anyhow::Error::msg)?;

        assert!(fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&running));
        assert!(pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&current)
            .is_none());
        assert!(sessions.durable_ssh_panes_for_test().is_empty());
        assert!(sessions.durable_ssh_aliases_for_test().is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The second desktop removes its project while the session of a pane it adopted runs on: nothing
/// is closed on the target, whoever holds control, and no record of the pane stays behind.
async fn assert_removal_leaves_running(
    fixture: &Fixture,
    viewer: Arc<DaemonServer>,
    viewer_root: &Path,
    workspace: &Path,
    pane: &str,
    running: &str,
) -> anyhow::Result<()> {
    assert_eq!(
        viewer
            .session_service()
            .adopted_ssh_panes_for_test()
            .into_keys()
            .collect::<Vec<_>>(),
        vec![pane]
    );
    // The mark is on disk: a restarted daemon removes the project the same way.
    drop(viewer);
    let (restarted, ssh_id) = ssh_desktop(fixture, viewer_root, workspace);
    let sessions = restarted.session_service();
    // So is the link to the project, whose pane list names the pane.
    let listed = Arc::clone(sessions)
        .as_machine_daemon_backend()
        .workspace_panes(&ssh_id)
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(listed.iter().any(|row| row.id == pane));
    sessions
        .handle_unregister_workspace(&ssh_id)
        .await
        .map_err(anyhow::Error::msg)?;

    assert!(fixture
        .host
        .terminal_service()
        .list_sessions()
        .iter()
        .any(|id| id == running));
    assert!(restarted
        .terminal_service()
        .paired()
        .descriptor(pane)
        .is_none());
    assert!(sessions.durable_ssh_panes_for_test().is_empty());
    assert!(sessions.durable_ssh_aliases_for_test().is_empty());
    assert!(sessions.adopted_ssh_panes_for_test().is_empty());
    Ok(())
}

/// Two desktops on one target: the first creates a session, the second shows it and then removes
/// its project. `first_in_control` decides whose control the target sees at that moment; `reattached`,
/// whether the second attaches to the session itself or finds it in the shared layout.
async fn removal_of_another_desktops_session(first_in_control: bool, reattached: bool) {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: remote_id.clone(),
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(session) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };
        let running = session.target.session_id.clone();
        let descriptor = Descriptor {
            host_id: host.host_id.clone(),
            generation: host.generation,
            target: session.target,
            after_sequence: None,
        };
        let target = fixture.host.session_service();
        target
            .put_layout_for(&remote_id, None, 0, one_leaf(&running))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;

        let viewer_root = root.path().join("viewer");
        let (viewer, ssh_id) = ssh_desktop(&fixture, &viewer_root, &workspace);
        let viewer = Arc::new(viewer);
        let pane = if reattached {
            // An older client does not name the project, and nothing is recorded for it.
            let unnamed = reattach(&viewer, descriptor.clone(), None).await?;
            assert!(viewer
                .session_service()
                .durable_ssh_panes_for_test()
                .is_empty());
            let named = reattach(&viewer, descriptor.clone(), Some(ssh_id.clone())).await?;
            assert_eq!(unnamed, named);
            // A project that overlaps this one never takes the pane from it.
            reattach(&viewer, descriptor, Some("ssh:overlapping".into())).await?;
            let sessions = viewer.session_service();
            for recorded in [
                sessions.durable_ssh_panes_for_test(),
                sessions.adopted_ssh_panes_for_test(),
            ] {
                assert_eq!(recorded.get(&named), Some(&ssh_id));
            }
            named
        } else {
            let shown = viewer
                .session_service()
                .read_layout(&ssh_id, None)
                .await
                .expect("a linked machine");
            leaf_session(&shown).to_owned()
        };
        // With no reservation the target takes the creating device to be in control, which is
        // the paired device here: its bare close would be accepted.
        let _other = if first_in_control {
            let mut controllers = target.machine_controllers.lock().await;
            Some(
                crate::daemon::session_service::DaemonSessionService::acquire_machine_controller_with(
                    &mut controllers,
                    &running,
                    "first-desktop",
                    true,
                )
                .map_err(anyhow::Error::msg)?,
            )
        } else {
            None
        };

        assert_removal_leaves_running(
            &fixture,
            viewer,
            &viewer_root,
            &workspace,
            &pane,
            &running,
        )
        .await
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_project_removal_passes_over_a_session_another_desktop_controls() {
    removal_of_another_desktops_session(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_project_removal_never_ends_a_session_it_did_not_create() {
    removal_of_another_desktops_session(false, false).await;
}

/// The project of a pane the desktop attached to itself outlives a restart of its daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reattached_ssh_pane_stays_with_its_project_after_a_restart() {
    removal_of_another_desktops_session(false, true).await;
}

async fn reattach(
    server: &Arc<DaemonServer>,
    descriptor: Descriptor,
    workspace_id: Option<String>,
) -> anyhow::Result<String> {
    let request = DaemonRequest::PairedTerminalReattach {
        descriptor,
        workspace_id,
    };
    match send_request(server, request).await? {
        DaemonResponse::PairedTerminalReattachOk { session_id, .. } => Ok(session_id),
        other => anyhow::bail!("the reattach was answered {other:?}"),
    }
}

/// The target restored a session, which makes it open to a bare close from any paired client.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_project_removal_leaves_a_restored_session_of_another_desktop_running() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let restored = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let host = fixture
            .paired_service
            .list()
            .await
            .map_err(|error| anyhow::anyhow!("hosts: {}", error.code))?
            .remove(0);
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let viewer_root = root.path().join("viewer");
        let (viewer, ssh_id) = ssh_desktop(&fixture, &viewer_root, &workspace);
        let shown = viewer
            .session_service()
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        let pane = leaf_session(&shown).to_owned();

        assert_removal_leaves_running(
            &fixture,
            Arc::new(viewer),
            &viewer_root,
            &workspace,
            &pane,
            &restored.restored.target.session_id,
        )
        .await
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The mark follows a pane to the session its target restored.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_keeps_the_adoption_mark_across_a_rebind() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let sessions = pane.desktop.session_service();
        sessions.mark_ssh_pane_adopted_for_test(&pane.old, RESTORED_PROJECT);
        let current = rebind(&pane).await?;
        assert_eq!(
            sessions
                .adopted_ssh_panes_for_test()
                .into_keys()
                .collect::<Vec<_>>(),
            vec![current]
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The target restored this desktop's pane twice while it was away, and the layout read opened
/// the newest session before the old pane moved there: the mark that gave it goes with the move.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_keeps_a_replaced_pane_of_this_desktop_its_own() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let store = root.path().join("paired_descriptors.json");
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let pane = restored_pane(&fixture, root.path(), &workspace, &store).await?;
        let sessions = pane.desktop.session_service();
        let host_id = pane
            .desktop
            .terminal_service()
            .paired()
            .descriptor(&pane.old)
            .expect("descriptor of the old pane")
            .host_id;
        let replacement = m::proxy_backend_id(&host_id, &pane.restored.target)?;
        sessions.record_ssh_paired_pane_for_test(&replacement, RESTORED_PROJECT);
        sessions.mark_ssh_pane_adopted_for_test(&replacement, RESTORED_PROJECT);
        assert_eq!(rebind(&pane).await?, replacement);
        assert!(sessions.adopted_ssh_panes_for_test().is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Closing a pending leaf answers while the target is silent, and the saved close is delivered
/// when it answers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_layout_close_of_a_pending_pane_does_not_wait_for_a_silent_target() {
    use crate::daemon::pane_continuity::store::PaneState;
    use crate::daemon::protocol::PaneContinuityState;
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        let target = fixture.host.session_service();
        let lost = processless_record(
            "lost-pane",
            &remote_id,
            &workspace,
            PaneState::Running,
            PaneContinuityState::None,
        );
        target
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(lost.session_id.clone(), lost);
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        target
            .put_layout_for(&remote_id, None, 0, one_leaf("lost-pane"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        target.plan_pane_recovery(false, None).await;
        let shown = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        let pending = leaf_session(&shown).to_owned();
        assert!(pending.starts_with("ssh-pending:"), "{pending}");

        let mut held = target.hold_machine_closes_for_test();
        let closing = tokio::spawn({
            let (sessions, pending) = (sessions.clone(), pending.clone());
            async move {
                sessions
                    .close_with(&pending, true)
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        let (_, reply) = tokio::time::timeout(Duration::from_secs(30), held.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("hook closed"))?;
        // Answered while the target still holds the close.
        tokio::time::timeout(Duration::from_secs(30), closing)
            .await??
            .map_err(anyhow::Error::msg)?;
        assert_eq!(sessions.close_intents().await.len(), 1);

        let _ = reply.send(Ok(()));
        let (_, ()) = answer_until(&mut held, Ok(()), sessions.flush_close_intents()).await?;
        assert!(sessions.close_intents().await.is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A pane closed on its target while this desktop was away: the status says the target ended it,
/// so no client resumes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_route_reports_a_pane_its_target_closed_as_ended() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: remote_id,
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(session) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let proxy = desktop
            .terminal_service()
            .paired()
            .install(
                Proxy::new(
                    Descriptor {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        target: session.target.clone(),
                        after_sequence: None,
                    },
                    desktop.terminal_service().output_hub().clone(),
                )
                .unwrap(),
            )
            .unwrap();
        let sessions = desktop.session_service();
        sessions.record_ssh_paired_pane_for_test(&proxy, &ssh_id);
        // Another device controls the pane and it still runs: the refusal, with its holder, stays.
        assert!(sessions
            .restored_ssh_pane_status_for_test(&proxy, "CONTROL_CONFLICT")
            .await
            .is_none());
        fixture
            .host
            .session_service()
            .handle_close(&session.target.session_id)
            .await
            .map_err(|error| anyhow::anyhow!("close: {error}"))?;
        sessions.announce_ssh_host_change_for_test(&host.host_id);

        // A desktop kept out by another device learns of the end as well.
        for refusal in ["SESSION_NOT_FOUND", "CONTROL_CONFLICT"] {
            let status = sessions
                .restored_ssh_pane_status_for_test(&proxy, refusal)
                .await
                .ok_or_else(|| anyhow::anyhow!("no status for the closed pane: {refusal}"))?;
            assert!(status.ended_on_target.is_some(), "{status:?}");
            assert!(status.replacement.is_none());
        }
        // A session the target has no record of may simply be lost: the pane stays resumable.
        let mut unknown = session.target.clone();
        unknown.session_id = "never-recorded".into();
        let lost = desktop
            .terminal_service()
            .paired()
            .install(
                Proxy::new(
                    Descriptor {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        target: unknown,
                        after_sequence: None,
                    },
                    desktop.terminal_service().output_hub().clone(),
                )
                .unwrap(),
            )
            .unwrap();
        sessions.record_ssh_paired_pane_for_test(&lost, &ssh_id);
        assert!(sessions
            .restored_ssh_pane_status_for_test(&lost, "SESSION_NOT_FOUND")
            .await
            .is_none());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// An id that names nothing on the target never reaches it, a project the target removed is
/// registered again, and a project that cannot be looked up gets no second copy here.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_layout_forwards_only_what_the_target_can_hold() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        let target = fixture.host.session_service();

        sessions
            .write_layout(&ssh_id, None, 0, one_leaf("gone-local-pane"))
            .await
            .map_err(|error| anyhow::anyhow!("put: {error:?}"))?;
        assert_eq!(leaf_session(&target.layout_for(&remote_id, None)), "");

        target
            .handle_unregister_workspace(&remote_id)
            .await
            .map_err(anyhow::Error::msg)?;
        // A write that arrives before any read must not seed the dropped project again.
        let cached = sessions.layout_for(&ssh_id, None);
        assert!(matches!(
            sessions
                .write_layout(&ssh_id, None, cached.revision, one_leaf("gone-local-pane"))
                .await,
            Err(crate::daemon::session_service::LayoutPutError::Unavailable)
        ));
        assert_eq!(target.layout_for(&remote_id, None).revision, 0);
        // The first read finds the project gone, the second registers it again.
        sessions.read_layout(&ssh_id, None).await;
        sessions.read_layout(&ssh_id, None).await;
        let again = register_workspace(&fixture.host_state, &workspace).await?;
        assert_ne!(again, remote_id);
        assert_eq!(target.layout_for(&again, None).revision, 1);
        assert_eq!(target.layout_for(&remote_id, None).revision, 0);

        let cached = sessions.layout_for(&ssh_id, None);
        std::fs::write(sessions.ssh_store_path_for_test(), b"not json")?;
        assert!(matches!(
            sessions
                .write_layout(&ssh_id, None, cached.revision, Vec::new())
                .await,
            Err(crate::daemon::session_service::LayoutPutError::Unavailable)
        ));
        assert_eq!(sessions.layout_for(&ssh_id, None), cached);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A close the target never confirmed must not forget the pane: with the host unreachable the
/// stored descriptor and the durable record stay, so a later close or Remove Project retries it
/// instead of orphaning a running PTY.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unconfirmed_ssh_close_keeps_the_pane_for_a_retry() {
    let root = tempfile::tempdir().unwrap();
    let workspace = std::fs::canonicalize(root.path())
        .unwrap()
        .join("ssh-target-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &workspace).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: workspace_id.clone(),
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(session) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };

        let desktop_root = root.path().join("desktop-daemon");
        let mut desktop = DaemonServer::new_with_paths(
            Some(desktop_root.join("config")),
            Some(desktop_root.join("auth")),
        );
        desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
        let terminal = desktop.terminal_service();
        let sessions = desktop.session_service();
        let proxy = Proxy::new(
            Descriptor {
                host_id: host.host_id.clone(),
                generation: host.generation,
                target: session.target.clone(),
                after_sequence: None,
            },
            terminal.output_hub().clone(),
        )
        .unwrap();
        let pane = terminal.paired().install(proxy).unwrap();
        sessions.record_ssh_paired_pane_for_test(&pane, "ssh:unreachable-project");

        // The relay is the only route to the host; without it the close cannot be confirmed.
        fixture.tasks.shutdown().await;
        crate::paired_host::secure_http::evict_sessions(&host.host_id, None);
        crate::paired_host::relay_mux::evict_host(&host.host_id);
        let closed = sessions.close_for_test(&pane).await;
        assert!(
            closed
                .as_ref()
                .is_err_and(|error| error.to_string().contains("REMOTE_CLOSE_FAILED")),
            "an unconfirmed close is reported: {closed:?}"
        );
        assert!(terminal.paired().descriptor(&pane).is_some());
        assert_eq!(
            sessions
                .durable_ssh_panes_for_test()
                .get(&pane)
                .map(String::as_str),
            Some("ssh:unreachable-project")
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A corrupt SSH pane record file must not break closes. A relay pane (a paired pane with no SSH
/// project) closes cleanly, and an SSH pane whose target is gone still closes and drops its
/// descriptor; the unreadable file is left as it is for diagnosis.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_corrupt_ssh_pane_record_does_not_break_paired_pane_closes() {
    let root = tempfile::tempdir().unwrap();
    let workspace = std::fs::canonicalize(root.path())
        .unwrap()
        .join("relay-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &workspace).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: workspace_id.clone(),
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(session) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };

        let desktop_root = root.path().join("desktop-daemon");
        let mut desktop = DaemonServer::new_with_paths(
            Some(desktop_root.join("config")),
            Some(desktop_root.join("auth")),
        );
        desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
        let terminal = desktop.terminal_service();
        let sessions = desktop.session_service();
        let install = |target: m::RemoteTerminalTarget| {
            let proxy = Proxy::new(
                Descriptor {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    target,
                    after_sequence: None,
                },
                terminal.output_hub().clone(),
            )
            .unwrap();
            terminal.paired().install(proxy).unwrap()
        };
        let relay_pane = install(session.target.clone());
        let ssh_pane = install(m::RemoteTerminalTarget {
            machine_id: session.target.machine_id.clone(),
            daemon_epoch: session.target.daemon_epoch,
            session_id: uuid::Uuid::new_v4().to_string(),
        });
        sessions.record_ssh_paired_pane_for_test(&ssh_pane, "ssh:corrupt-project");
        let file = sessions.corrupt_ssh_pane_records_for_test();

        sessions
            .close_for_test(&relay_pane)
            .await
            .map_err(|error| anyhow::anyhow!("relay pane close: {error}"))?;
        assert!(
            fixture
                .host
                .terminal_service()
                .list_sessions()
                .contains(&session.target.session_id),
            "a relay pane close is a detach on this path; its host session is the relay's to end"
        );
        sessions
            .close_for_test(&ssh_pane)
            .await
            .map_err(|error| anyhow::anyhow!("SSH pane close: {error}"))?;
        assert!(terminal.paired().descriptor(&ssh_pane).is_none());
        assert_eq!(std::fs::read(&file)?, b"{not json");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// G1. One list across the loopback host, a host that fails, and a host that hangs.
/// The hung host returns the seeded cache and is marked stale. The failure stays an entry.
#[cfg(feature = "hub")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loopback_fleet_lists_a_live_host_a_failure_and_a_stale_cache() {
    let root = tempfile::tempdir().unwrap();
    let host_root = root.path().join("remote-workspace");
    std::fs::create_dir_all(&host_root).unwrap();
    let host_root = std::fs::canonicalize(&host_root).unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host_view = fixture.pair().await?;
        let workspace_id = register_workspace(&fixture.host_state, &host_root).await?;
        let machine_client = MachineClient::new();
        let created = machine_client
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host_view.host_id.clone(),
                    generation: host_view.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id,
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let session = match created.result {
            OperationResult::CreateSession(session) => session,
            other => anyhow::bail!("expected a session, got {other:?}"),
        };
        let control = LiveAndFakeHosts {
            live_host: host_view.host_id.clone(),
            generation: host_view.generation,
            client: machine_client,
            service: &fixture.paired_service,
        };
        let mut cache = std::collections::HashMap::new();
        cache.insert(
            "hung".into(),
            vec![serde_json::json!({"sessionId": "cached-before-hang"})],
        );
        let entries = ferryx_hub::fleet::list_hosts(
            &control,
            &[
                host_view.host_id.clone(),
                "missing-host".into(),
                "hung".into(),
            ],
            std::time::Duration::from_secs(5),
            &mut cache,
        )
        .await;
        assert!(
            entries[0]
                .sessions
                .iter()
                .any(|entry| entry["sessionId"] == session.target.session_id),
            "live host lists the pane: {entries:?}"
        );
        assert!(entries[0].error.is_none());
        assert!(!entries[0].stale);
        assert!(entries[1].error.as_ref().unwrap().contains("missing-host"));
        assert!(!entries[1].stale);
        assert!(entries[2].stale, "a hung host serves the cache");
        assert_eq!(entries[2].sessions[0]["sessionId"], "cached-before-hang");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    fixture.close().await;
    outcome.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paired_machine_input_is_fenced_by_the_admitted_host_controller() {
    use futures_util::FutureExt;

    async fn assert_host_size(
        sessions: &crate::daemon::session_service::DaemonSessionService,
        id: &str,
        generation: u64,
        hub: &TerminalOutputHub,
        host_id: &str,
        expected: &[u8],
    ) {
        let (_, mut output) = hub.subscribe(host_id).unwrap();
        sessions
            .write_machine_input(id, generation, b"stty size\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut bytes = Vec::new();
            loop {
                bytes.extend_from_slice(&output.recv().await.unwrap().bytes);
                if bytes
                    .windows(expected.len())
                    .any(|window| window == expected)
                {
                    break;
                }
            }
        })
        .await
        .expect("host PTY must report the expected geometry");
    }

    async fn output_barrier(
        sessions: &crate::daemon::session_service::DaemonSessionService,
        id: &str,
        generation: u64,
        hub: &TerminalOutputHub,
        host_id: &str,
    ) {
        let (_, mut output) = hub.subscribe(host_id).unwrap();
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let (left, right) = marker.split_at(16);
        sessions
            .write_machine_input(
                id,
                generation,
                format!("printf '%s%s\\n' '{left}' '{right}'\n").as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut bytes = Vec::new();
            loop {
                bytes.extend_from_slice(&output.recv().await.unwrap().bytes);
                if bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes())
                {
                    break;
                }
            }
        })
        .await
        .expect("host shell must execute the accepted input");
    }

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("input-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let desktop = crate::remote::server::machine_input_fixture::Fixture::new().await;
    let outcome = std::panic::AssertUnwindSafe(async {
        let mut shell = portable_pty::CommandBuilder::new("/bin/sh");
        shell.args(["-s"]);
        shell.env_remove("ENV");
        shell.env_remove("BASH_ENV");
        fixture.host.session_service().set_test_shell_command(shell);
        let host = fixture.pair().await.unwrap();
        let workspace_id = register_workspace(&fixture.host_state, &workspace).await.unwrap();
        let client = MachineClient::new();
        let response = client.execute(&fixture.paired_service, OperationRequest {
            host_id: host.host_id.clone(),
            generation: host.generation,
            operation: Operation::CreateSession { request: m::CreateSessionRequest {
                request_id: uuid::Uuid::new_v4().to_string(), workspace_id,
                worktree: None, worktree_path: None, cols: 80, rows: 24, inherit_from_session_id: None,
                cwd_relative: None, startup: m::Startup::Shell, shell: None,
                opener: None,
            } },
        }).await.unwrap();
        let OperationResult::CreateSession(session) = response.result else {
            panic!("expected created host session");
        };
        let descriptor = Descriptor {
            host_id: host.host_id, generation: host.generation,
            target: session.target.clone(), after_sequence: None,
        };
        let terminal = desktop.owner.terminal_service();
        let sessions = crate::daemon::session_service::daemon_sessions(
            desktop
                .state
                .machine_services
                .as_ref()
                .unwrap()
                .sessions
                .as_ref(),
        );
        let mut proxy = Proxy::new(descriptor.clone(), terminal.output_hub().clone()).unwrap();
        let id = proxy.id().to_owned();
        assert_eq!(terminal.paired().install(proxy).unwrap(), id);
        let unattached = sessions.machine_input_generation(&id);
        assert_eq!(unattached, 0);
        assert_eq!(terminal.paired().recovery_outcome(&id).unwrap().generation, None);
        terminal.paired().detach(&id).await.unwrap();

        proxy = Proxy::new(descriptor.clone(), terminal.output_hub().clone()).unwrap();
        proxy.reattach(&client, &fixture.paired_service).await.unwrap();
        let first = proxy.controller().unwrap().0;
        terminal.paired().install(proxy).unwrap();
        assert_eq!(terminal.paired().recovery_outcome(&id).unwrap().generation, Some(first));
        assert_eq!(sessions.machine_input_generation(&id), first);
        assert_ne!(first, 0);
        let lease = {
            let mut controllers = sessions.machine_controllers.lock().await;
            crate::daemon::session_service::DaemonSessionService::acquire_machine_controller(
                &mut controllers, &id, "machine-socket",
            ).unwrap()
        };
        let host_terminal = fixture.host.terminal_service();
        output_barrier(sessions, &id, first, host_terminal.output_hub(), &session.target.session_id).await;
        terminal.paired().detach(&id).await.unwrap();
        let mut proxy = Proxy::new(descriptor.clone(), terminal.output_hub().clone()).unwrap();
        proxy.reattach(&client, &fixture.paired_service).await.unwrap();
        let second = proxy.controller().unwrap().0;
        assert!(second > first);
        terminal.paired().install(proxy).unwrap();
        assert_eq!(terminal.paired().recovery_outcome(&id).unwrap().generation, Some(second));
        assert_eq!(sessions.machine_input_generation(&id), second);
        assert_ne!(second, 0);

        let forbidden = workspace.join("stale-input-executed");
        let stale = format!("printf stale > '{}'\n", forbidden.display());
        for generation in [unattached, first] {
            let error = sessions.write_machine_input(&id, generation, stale.as_bytes()).await.unwrap_err();
            assert!(error.contains("STALE_GENERATION"), "{error}");
        }
        output_barrier(sessions, &id, second, host_terminal.output_hub(), &session.target.session_id).await;
        assert!(!forbidden.exists());
        let controllers = sessions.machine_controllers.lock().await;
        assert_eq!(controllers[&id].generation, lease.generation);
        assert_eq!(controllers[&id].device, "machine-socket");
        assert!(!*lease.cancelled.borrow());
        drop(controllers);

        let source = desktop.create().await;
        sessions.retain_paired_metadata_for_test(source["target"]["sessionId"].as_str().unwrap(), &id);
        sessions.record_desktop_geometry(&id, 80, 24);
        drop(lease);
        let mut paired = source.clone();
        paired["target"]["sessionId"] = id.clone().into();
        {
            let mut controllers = sessions.machine_controllers.lock().await;
            controllers.remove(&id);
        }
        let mut phone = desktop.attach(&paired).await;
        let generation = sessions.machine_controllers.lock().await[&id].generation;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        phone.send(Message::Text(serde_json::json!({
            "type":"resize", "generation":generation.to_string(), "cols":110, "rows":40,
        }).to_string().into())).await.unwrap();
        phone.send(Message::Text(r#"{"type":"ping"}"#.into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Message::Text(text) = phone.next().await.unwrap().unwrap() {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_ne!(value["type"], "error", "{value}");
                    if value["type"] == "pong" { break; }
                }
            }
        }).await.unwrap();
        assert_host_size(sessions, &id, second, host_terminal.output_hub(), &session.target.session_id, b"40 110").await;
        let (entered, release, finished) = crate::remote::server::machine_teardown_probe::register(&format!("restore:{id}"));
        phone.send(Message::Close(None)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), entered).await.unwrap().unwrap();
        terminal.paired().detach(&id).await.unwrap();
        let mut recovering = Proxy::new(descriptor.clone(), terminal.output_hub().clone()).unwrap();
        recovering.set_recovery(fixture.paired_service.clone());
        recovering.recovery_failed(&crate::paired_host::client::ClientError::local("PERMISSION_DENIED"));
        terminal.paired().install(recovering).unwrap();
        assert_eq!(sessions.resize_machine_input(&id, 0, 120, 50).await.unwrap_err(), "SESSION_INPUT_UNAVAILABLE");
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), finished).await.unwrap().unwrap();
        let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        terminal.paired().block_actor(&id, blocked_tx, resume_rx);
        tokio::time::timeout(Duration::from_secs(3), blocked_rx).await.unwrap().unwrap();
        let (mut cancelled_restore, enqueued) = terminal.paired().resize_with_enqueue_receipt(&id, 0, 200, 60);
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                result = &mut cancelled_restore => panic!("blocked actor completed resize: {result:?}"),
                receipt = enqueued => receipt.expect("resize entered actor queue"),
            }
        }).await.unwrap();
        drop(cancelled_restore);
        resume_tx.send(()).unwrap();
        let (recovery_entered, recovery_release) = tokio::time::timeout(
            Duration::from_secs(3), terminal.paired().hold_next_recovery(&id),
        ).await.unwrap();
        let mut recovery = terminal.paired().subscribe_recovery_outcome(&id).unwrap();
        terminal.paired().get_or_rearm(descriptor, terminal.output_hub().clone(), fixture.paired_service.clone(), None).unwrap();
        tokio::time::timeout(Duration::from_secs(3), recovery_entered).await.unwrap().unwrap();
        let (mut cancelled_recovery_resize, enqueued) = terminal.paired().resize_with_enqueue_receipt(&id, 0, 210, 65);
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                result = &mut cancelled_recovery_resize => panic!("held recovery completed resize: {result:?}"),
                receipt = enqueued => receipt.expect("resize queued during recovery hold"),
            }
        }).await.unwrap();
        drop(cancelled_recovery_resize);
        recovery_release.send(()).unwrap();
        let recovered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let outcome = recovery.borrow_and_update().clone();
                if outcome.state == "proxy_attached" { break outcome.generation.unwrap(); }
                recovery.changed().await.unwrap();
            }
        }).await.unwrap();
        assert_host_size(sessions, &id, recovered, host_terminal.output_hub(), &session.target.session_id, b"24 80").await;
        terminal.paired().detach(&id).await.unwrap();
    }).catch_unwind().await;
    desktop.cleanup().await;
    fixture.close().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(feature = "hub")]
struct LiveAndFakeHosts<'a> {
    live_host: String,
    generation: crate::scoped_contracts::Epoch,
    client: MachineClient,
    service: &'a crate::paired_host::service::PairedHostService,
}

#[cfg(feature = "hub")]
#[async_trait::async_trait]
impl ferryx_hub::agent_control::AgentControl for LiveAndFakeHosts<'_> {
    async fn execute(
        &self,
        host_id: Option<&str>,
        op: ferryx_hub::agent_control::AgentOp,
    ) -> Result<serde_json::Value, ferryx_hub::HubError> {
        let host = host_id.unwrap_or("local");
        if host == "hung" {
            std::future::pending::<()>().await;
        }
        if host != self.live_host {
            return Err(ferryx_hub::HubError::message(format!("host {host} failed")));
        }
        let request =
            crate::hub_runtime::to_agent_control_op(&op).map_err(ferryx_hub::HubError::message)?;
        let response = self
            .client
            .execute(
                self.service,
                OperationRequest {
                    host_id: self.live_host.clone(),
                    generation: self.generation,
                    operation: Operation::AgentControl {
                        op: request,
                        fence: None,
                    },
                },
            )
            .await
            .map_err(|error| ferryx_hub::HubError::message(format!("{error:?}")))?;
        match response.result {
            OperationResult::AgentControl(value) => Ok(value),
            other => Err(ferryx_hub::HubError::message(format!(
                "unexpected {other:?}"
            ))),
        }
    }
}

const SSH_HOST: &str = "ssh-layout-target";

fn one_leaf(backend_session_id: &str) -> Vec<m::SharedTab> {
    serde_json::from_value(serde_json::json!([{
        "id": "tab",
        "kind": "terminal",
        "label": "shell",
        "pinned": false,
        "paneTree": {
            "type": "leaf",
            "leafId": "leaf",
            "backendSessionId": backend_session_id,
        },
    }]))
    .unwrap()
}

fn leaf_session(layout: &m::SharedLayout) -> &str {
    match layout.tabs[0].pane_tree.as_ref() {
        Some(m::SharedPane::Leaf {
            backend_session_id, ..
        }) => backend_session_id,
        other => panic!("expected one leaf, got {other:?}"),
    }
}

/// A desktop daemon with `repo_root` registered as an SSH project of the paired host.
fn ssh_desktop(fixture: &Fixture, root: &Path, repo_root: &Path) -> (DaemonServer, String) {
    let mut desktop =
        DaemonServer::new_with_paths(Some(root.join("config")), Some(root.join("auth")));
    desktop.set_paired_hosts_for_test(fixture.paired_service.clone());
    desktop
        .terminal_service()
        .paired()
        .set_store_path(root.join("paired_descriptors.json"));
    let store = desktop.session_service().ssh_store_path_for_test();
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    std::fs::write(
        &store,
        serde_json::to_vec(&crate::ipc::ssh::SshHostStore {
            hosts: vec![crate::ssh::SshHost {
                os: None,
                id: SSH_HOST.into(),
                label: "Target".into(),
                hostname: "target.invalid".into(),
                username: None,
                port: None,
                identity_file: None,
                jump_host: None,
                source: crate::ssh::SshHostSource::Manual,
                auth_method: crate::ssh::SshAuthMethod::Agent,
                disabled: None,
                shell: None,
            }],
            tombstones: vec![],
        })
        .unwrap(),
    )
    .unwrap();
    let workspace_id = add_ssh_project(&store, SSH_HOST, repo_root);
    (desktop, workspace_id)
}

fn add_ssh_project(store: &Path, host_id: &str, repo_root: &Path) -> String {
    // A project is stored as the probe of its host reports it: on Windows a drive path, never the
    // `\\?\` form `canonicalize` returns, and marked with its platform.
    let repo_root = repo_root.to_string_lossy();
    let repo_root = repo_root.strip_prefix(r"\\?\").unwrap_or(&repo_root);
    let workspace_id = crate::ssh::projects::identity(host_id, repo_root);
    let project = serde_json::from_value(serde_json::json!({
        "platform": if cfg!(windows) { "windows" } else { "posix" },
        "workspaceId": workspace_id,
        "hostId": host_id,
        "repoRoot": repo_root,
        "gitRoot": null,
        "gitRemote": null,
    }))
    .unwrap();
    crate::ssh::projects::persist(store, project).unwrap();
    workspace_id
}

/// One machine saved as two SSH hosts: the projects of both keep reading its documents, in
/// either order, though the paired row stores one of the two.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_layout_answers_both_ssh_hosts_of_one_machine() {
    const LAN: &str = "ssh-one-machine-lan";
    const VPN: &str = "ssh-one-machine-vpn";
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, _) = ssh_desktop(&fixture, &root.path().join("desktop"), &workspace);
        let sessions = desktop.session_service();
        let store = sessions.ssh_store_path_for_test();
        let mut saved: crate::ipc::ssh::SshHostStore =
            serde_json::from_slice(&std::fs::read(&store)?)?;
        for id in [LAN, VPN] {
            let mut entry = saved.hosts[0].clone();
            entry.id = id.into();
            saved.hosts.push(entry);
        }
        std::fs::write(&store, serde_json::to_vec(&saved)?)?;
        let first = add_ssh_project(&store, LAN, &workspace);
        let second = add_ssh_project(&store, VPN, &workspace);
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, LAN.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        fixture
            .paired_service
            .link_ssh_alias(host.host_id.clone(), host.generation, VPN.into())
            .await
            .map_err(|error| anyhow::anyhow!("alias: {}", error.code))?;

        for project in [&first, &second, &first, &second] {
            anyhow::ensure!(
                sessions.read_layout(project, None).await.is_some(),
                "{project} lost its machine"
            );
        }
        anyhow::Ok(())
    }
    .await;
    fixture.close().await;
    outcome.unwrap();
}

/// Desktops not linked to their SSH machine yet, each with an old document of its own at the
/// machine's revision: no read, poll or write is answered from it. After the link an edit based on
/// it is refused once and then applied onto the machine's document.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_documents_of_an_unlinked_machine_are_unknown_and_never_overwrite_its_own() {
    use crate::daemon::session_service::{LayoutPutError, ViewPutError};
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (writer, ssh_id) = ssh_desktop(&fixture, &root.path().join("writer"), &workspace);
        let (reader, _) = ssh_desktop(&fixture, &root.path().join("reader"), &workspace);
        let (writer, reader) = (writer.session_service(), reader.session_service());
        let target = fixture.host.session_service();
        target
            .put_layout_for(&remote_id, None, 0, one_leaf("theirs"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        writer
            .put_layout_for(&ssh_id, None, 0, one_leaf("ours"))
            .await
            .map_err(|error| anyhow::anyhow!("local put: {error:?}"))?;
        for revision in 0..3 {
            reader
                .put_layout_for(&ssh_id, None, revision, one_leaf("ours"))
                .await
                .map_err(|error| anyhow::anyhow!("local put: {error:?}"))?;
        }
        let order = |keys: [&str; 2]| Some(keys.map(str::to_owned).to_vec());
        target
            .write_view(&remote_id, 0, order(["main", "wt:a"]), Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("target view: {error:?}"))?;

        // The host name resolves to nothing, so the machine cannot be linked either.
        let poll = Duration::from_secs(20);
        assert_eq!(writer.read_current_layout(&ssh_id, None).await, None);
        assert_eq!(writer.read_layout(&ssh_id, None).await, None);
        assert_eq!(writer.await_layout(&ssh_id, None, 0, &[], poll).await, None);
        assert!(matches!(
            writer.write_layout(&ssh_id, None, 1, Vec::new()).await,
            Err(LayoutPutError::Unavailable)
        ));
        assert_eq!(writer.read_view(&ssh_id).await, None);
        assert_eq!(writer.await_view(&ssh_id, 1, poll).await, None);
        let dragged = order(["wt:a", "main"]);
        assert!(matches!(
            writer
                .write_view(&ssh_id, 0, dragged.clone(), Vec::new())
                .await,
            Err(ViewPutError::Unavailable)
        ));

        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;

        // The same writes again, still based on the documents of this desktop.
        let Err(LayoutPutError::Conflict(current)) =
            writer.write_layout(&ssh_id, None, 1, Vec::new()).await
        else {
            anyhow::bail!("an edit of another document was taken for one of the machine's");
        };
        assert_eq!((current.revision, current.tabs.len()), (2, 1));
        assert_eq!(leaf_session(&target.layout_for(&remote_id, None)), "theirs");
        let mut tabs = current.tabs;
        tabs[0].label = "renamed".into();
        // The machine's document can be another one at the same revision.
        let another = m::LayoutBase {
            revision: current.revision,
            start_id: Some("another".into()),
        };
        assert!(matches!(
            writer
                .write_layout(&ssh_id, None, another, tabs.clone())
                .await,
            Err(LayoutPutError::Conflict(_))
        ));
        writer
            .write_layout(&ssh_id, None, current.revision, tabs)
            .await
            .map_err(|error| anyhow::anyhow!("rebased put: {error:?}"))?;
        let held = target.layout_for(&remote_id, None);
        assert_eq!(held.revision, 3);
        assert_eq!(held.tabs[0].label, "renamed");
        assert_eq!(leaf_session(&held), "theirs");

        let Err(ViewPutError::Conflict(view)) = writer
            .write_view(&ssh_id, 0, dragged.clone(), Vec::new())
            .await
        else {
            anyhow::bail!("an order based on no view of the machine was accepted");
        };
        writer
            .write_view(&ssh_id, view.revision, dragged.clone(), Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("rebased view: {error:?}"))?;
        let stored = target.read_view(&remote_id).await.expect("its own view");
        assert_eq!(Some(stored.worktree_order), dragged);

        // A poll that holds the other document's revision hears of the machine's at once.
        let heard = reader
            .await_layout(&ssh_id, None, 3, &[], poll)
            .await
            .expect("a linked machine");
        assert_eq!(heard.revision, 4);
        assert_eq!(heard.tabs[0].label, "renamed");
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A plain SSH server: once it answered that it has no Ferryx, this desktop's documents are the only
/// ones, also after a restart. A Ferryx installed later owns them: its own tabs and order stay, and
/// what was kept here is added.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_documents_of_a_target_without_ferryx_are_kept_here_until_it_gets_one() {
    use crate::daemon::session_service::{LayoutPutError, ViewPutError};
    run_ssh_commands_here();
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let open = || -> anyhow::Result<(DaemonServer, String)> {
            let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
            let store = desktop.session_service().ssh_store_path_for_test();
            let hosts = std::fs::read_to_string(&store)?;
            std::fs::write(&store, hosts.replace("target.invalid", LOCAL_SSH_HOSTNAME))?;
            Ok((desktop, ssh_id))
        };
        let (desktop, ssh_id) = open()?;
        let sessions = desktop.session_service();
        let mut ours = one_leaf("ours");
        ours[0].id = "our-tab".into();
        let order = |keys: [&str; 2]| Some(keys.map(str::to_owned).to_vec());

        // Not asked yet: nothing is known of the machine.
        assert!(matches!(
            sessions.write_layout(&ssh_id, None, 0, ours.clone()).await,
            Err(LayoutPutError::Unavailable)
        ));
        let asked = sessions.read_current_layout(&ssh_id, None).await;
        assert_eq!(asked.expect("the machine answers").revision, 0);

        let saved = sessions
            .write_layout(&ssh_id, None, 0, ours.clone())
            .await
            .map_err(|error| anyhow::anyhow!("plain put: {error:?}"))?;
        assert_eq!(saved.revision, 1);
        let ordered = sessions
            .write_view(&ssh_id, 0, order(["wt:a", "main"]), Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("plain view: {error:?}"))?;
        assert_eq!(sessions.read_view(&ssh_id).await, Some(ordered.clone()));
        drop(desktop);

        let (desktop, _) = open()?;
        let sessions = desktop.session_service();
        assert_eq!(sessions.read_layout(&ssh_id, None).await, Some(saved));
        assert_eq!(sessions.read_view(&ssh_id).await, Some(ordered.clone()));

        // Its Ferryx has documents of another desktop by now, at the same revisions.
        let target = fixture.host.session_service();
        target
            .put_layout_for(&remote_id, None, 0, one_leaf("theirs"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let theirs = target
            .write_view(&remote_id, 0, order(["main", "wt:a"]), Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("target view: {error:?}"))?;
        assert_eq!(theirs.revision, ordered.revision);
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;

        // An edit based on what was kept here is refused, and nothing of either side is lost.
        assert!(matches!(
            sessions.write_layout(&ssh_id, None, 1, Vec::new()).await,
            Err(LayoutPutError::Conflict(_))
        ));
        let held = target.layout_for(&remote_id, None);
        assert_eq!(leaf_session(&held), "theirs");
        let ids: Vec<_> = held.tabs.iter().map(|tab| tab.id.as_str()).collect();
        assert_eq!(ids, ["tab", "our-tab"]);

        assert!(matches!(
            sessions
                .write_view(&ssh_id, 1, order(["wt:a", "main"]), Vec::new())
                .await,
            Err(ViewPutError::Unavailable)
        ));
        let poll = Duration::from_secs(20);
        assert_eq!(sessions.await_view(&ssh_id, 1, poll).await, None);
        let fresh = sessions.read_view(&ssh_id).await.expect("a linked machine");
        assert_eq!(fresh.worktree_order, theirs.worktree_order);
        assert_eq!(target.read_view(&remote_id).await, Some(theirs));

        // A tab closed on the machine since then does not come back.
        target
            .put_layout_for(&remote_id, None, held.revision, one_leaf("theirs"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let shown = sessions.read_layout(&ssh_id, None).await;
        assert_eq!(shown.expect("a linked machine").tabs.len(), 1);
        assert_eq!(target.layout_for(&remote_id, None).tabs.len(), 1);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A pane a phone opened on an SSH host without Ferryx gets its tab in the documents kept here. Once
/// the host has Ferryx, that one places its panes and this daemon leaves them alone.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phones_pane_on_a_plain_ssh_host_gets_a_tab_in_the_document_kept_here() {
    run_ssh_commands_here();
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        let store = sessions.ssh_store_path_for_test();
        let hosts = std::fs::read_to_string(&store)?;
        std::fs::write(&store, hosts.replace("target.invalid", LOCAL_SSH_HOSTNAME))?;
        let recorder = &sessions.pane_records;
        let open = |id: &str, cwd: &Path, slug: Option<&str>| -> anyhow::Result<()> {
            let mut record = processless_record(
                id,
                &ssh_id,
                cwd,
                crate::daemon::pane_continuity::store::PaneState::Running,
                crate::daemon::protocol::PaneContinuityState::None,
            );
            record.worktree = slug.map(|slug| crate::worktree::WorktreeIdentity {
                ws_id: ssh_id.clone(),
                slug: slug.into(),
            });
            recorder.stage_spawned(record, Some(m::SessionOpener::Viewer));
            recorder.flush_blocking()?;
            Ok(())
        };
        let shown = |key: &str| sessions.layout_for(&ssh_id, Some(key));

        // What the host holds is unknown until it was asked.
        open("in-main", &workspace.join("src"), None)?;
        sessions.place_awaited_pane("in-main").await;
        assert_eq!(shown("main").revision, 0);
        let asked = sessions.read_current_layout(&ssh_id, Some("main")).await;
        assert_eq!(asked.expect("the machine answers").revision, 0);

        open("in-worktree", &workspace, Some("feat"))?;
        open("elsewhere", &root.path().join("other"), None)?;
        for id in ["in-main", "in-worktree", "elsewhere"] {
            sessions.place_awaited_pane(id).await;
        }
        assert_eq!(leaf_session(&shown("main")), "in-main");
        assert_eq!(shown("main").tabs.len(), 1);
        assert_eq!(leaf_session(&shown("wt:feat")), "in-worktree");
        let read = sessions.read_layout(&ssh_id, Some("main")).await;
        assert_eq!(read, Some(shown("main")), "what phones and windows read");
        let waits = |id: &str| recorder.get(id).unwrap().tab.is_some();
        assert!(!waits("in-main") && !waits("in-worktree") && waits("elsewhere"));

        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let kept = shown("main");
        open("linked", &workspace, None)?;
        sessions.place_awaited_pane("linked").await;
        assert_eq!(shown("main"), kept);
        assert_eq!(
            fixture
                .host
                .session_service()
                .layout_for(&remote_id, Some("main"))
                .revision,
            0
        );
        assert!(!waits("linked"));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Where an SSH project keeps its worktree `slug` on its machine.
fn ssh_worktree_digest(workspace: &Path, ssh_id: &str, slug: &str) -> String {
    let folder = format!("ssh-{}", &ssh_id["ssh:".len()..][..12]);
    let root = workspace.canonicalize().unwrap();
    let path = root.join(".ferryx-worktrees").join(folder).join(slug);
    ferryx_foundation::worktree_naming::worktree_digest_key(&path.to_string_lossy())
}

/// A desktop that opened a project over SSH and the machine that has it keep worktrees in folders of
/// their own. One slug in both names two worktrees, and each has its document on that machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_slug_of_an_ssh_desktop_and_its_target_names_two_documents() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let named = |id: &str| {
            let mut tabs = one_leaf("");
            tabs[0].id = id.into();
            tabs
        };
        let slug = Some("wt:feat");
        let target = fixture.host.session_service();
        let theirs = target
            .put_layout_for(&remote_id, slug, 0, named("theirs"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;

        let sessions = desktop.session_service();
        let read = sessions.read_layout(&ssh_id, slug).await;
        assert_eq!(read.expect("a linked machine").revision, 0);
        let written = sessions
            .write_layout(&ssh_id, slug, 0, named("ours"))
            .await
            .map_err(|error| anyhow::anyhow!("put: {error:?}"))?;
        assert_eq!(written.worktree_key.as_deref(), slug);
        assert_eq!(target.layout_for(&remote_id, slug), theirs);
        let digest = ssh_worktree_digest(&workspace, &ssh_id, "feat");
        let ours = target.layout_for(&remote_id, Some(&digest));
        assert_eq!(ours.tabs, named("ours"));
        let read = sessions.read_layout(&ssh_id, slug).await;
        assert_eq!(read.expect("a linked machine").tabs, named("ours"));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// What an installed desktop kept for a worktree of an SSH project under the digest of its path joins
/// the document of that worktree, and that desktop goes on under the key it knows.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_document_of_an_ssh_worktree_joins_its_own() {
    run_ssh_commands_here();
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path()).canonicalize().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        let store = sessions.ssh_store_path_for_test();
        let hosts = std::fs::read_to_string(&store)?;
        std::fs::write(&store, hosts.replace("target.invalid", LOCAL_SSH_HOSTNAME))?;
        let asked = sessions.read_current_layout(&ssh_id, None).await;
        assert_eq!(asked.expect("the machine answers").revision, 0);

        let digest = ssh_worktree_digest(&workspace, &ssh_id, "feat");
        let kept = one_leaf("");
        let old = sessions
            .write_layout(&ssh_id, Some(&digest), 0, kept.clone())
            .await
            .map_err(|error| anyhow::anyhow!("put: {error:?}"))?;
        assert_eq!(old.revision, 1);

        let own = sessions.read_layout(&ssh_id, Some("wt:feat")).await;
        let own = own.expect("a layout kept here");
        assert_eq!((own.revision, &own.tabs), (2, &kept));
        let old = sessions.read_layout(&ssh_id, Some(&digest)).await;
        let old = old.expect("a layout kept here");
        assert_eq!((old.revision, &old.tabs), (2, &kept));
        assert_eq!(old.worktree_key, Some(digest));
        let stored = sessions.pane_continuity.layouts();
        let of_project = stored
            .layouts
            .iter()
            .filter(|layout| layout.workspace_id == ssh_id);
        assert_eq!(of_project.count(), 1);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Tabs kept here that do not fit beside those of a Ferryx installed later stay here, shown and
/// editable, and reach it once there is room.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_tabs_that_do_not_fit_the_target_stay_here_until_they_do() {
    run_ssh_commands_here();
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        let store = sessions.ssh_store_path_for_test();
        let hosts = std::fs::read_to_string(&store)?;
        std::fs::write(&store, hosts.replace("target.invalid", LOCAL_SSH_HOSTNAME))?;
        let tabs = |name: &str, count: usize| -> Vec<m::SharedTab> {
            (0..count)
                .map(|index| {
                    let mut tab = one_leaf("").remove(0);
                    tab.id = format!("{name}-{index}");
                    tab
                })
                .collect()
        };

        let asked = sessions.read_current_layout(&ssh_id, None).await;
        assert_eq!(asked.expect("the machine answers").revision, 0);
        let ours = tabs("ours", 2);
        sessions
            .write_layout(&ssh_id, None, 0, ours.clone())
            .await
            .map_err(|error| anyhow::anyhow!("plain put: {error:?}"))?;
        let target = fixture.host.session_service();
        let theirs = target
            .put_layout_for(&remote_id, None, 0, tabs("theirs", 127))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;

        let shown = sessions.read_layout(&ssh_id, None).await;
        let shown = shown.expect("a layout kept here");
        assert_eq!(shown.tabs, ours);
        let mut renamed = ours;
        renamed[1].label = "renamed".into();
        let saved = sessions
            .write_layout(&ssh_id, None, shown.revision, renamed.clone())
            .await
            .map_err(|error| anyhow::anyhow!("put here: {error:?}"))?;
        assert_eq!(saved.tabs, renamed);
        assert_eq!(target.layout_for(&remote_id, None), theirs);

        let mut expected = tabs("theirs", 126);
        target
            .put_layout_for(&remote_id, None, theirs.revision, expected.clone())
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        expected.extend(renamed);
        let shown = sessions.read_layout(&ssh_id, None).await;
        assert_eq!(shown.expect("a linked machine").tabs, expected);
        assert_eq!(target.layout_for(&remote_id, None).tabs, expected);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A record of the targets without Ferryx that cannot be parsed is set aside, and a linked project
/// is served by its target all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_malformed_record_of_plain_ssh_targets_is_set_aside() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        let mut tabs = one_leaf("");
        tabs[0].id = "theirs".into();
        fixture
            .host
            .session_service()
            .put_layout_for(&remote_id, None, 0, tabs.clone())
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;

        let durable = sessions.remote_sessions_path.parent().unwrap();
        std::fs::create_dir_all(durable)?;
        let record = durable.join("plain_ssh_targets.json");
        std::fs::write(&record, "{not json")?;
        let shown = sessions.read_layout(&ssh_id, None).await;
        assert_eq!(shown.expect("a linked machine").tabs, tabs);
        let order = Some(vec!["main".to_owned()]);
        let ordered = sessions
            .write_view(&ssh_id, 0, order.clone(), Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("view: {error:?}"))?;
        assert_eq!(Some(ordered.worktree_order), order);

        assert!(!record.exists());
        let mut aside = Vec::new();
        for entry in std::fs::read_dir(durable)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("plain_ssh_targets.json.corrupt-") {
                aside.push(std::fs::read_to_string(entry.path())?);
            }
        }
        assert_eq!(aside, ["{not json"]);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Two projects of one SSH host that refuses every connection with `text`.
#[cfg(unix)]
struct RefusingHost {
    desktop: Arc<DaemonServer>,
    projects: [String; 2],
    says: std::path::PathBuf,
}

#[cfg(unix)]
impl RefusingHost {
    fn new(fixture: &Fixture, root: &Path, name: &str, text: &str) -> anyhow::Result<Self> {
        let hostname = format!("{name}.{LOCAL_SSH_HOSTNAME}");
        let says = run_ssh_commands_here().join(format!("{hostname}.says"));
        std::fs::write(&says, text)?;
        let first = ssh_target_project(root);
        let second = root.join("second-project");
        std::fs::create_dir_all(&second)?;
        let (desktop, project) = ssh_desktop(fixture, &root.join("viewer"), &first);
        let store = desktop.session_service().ssh_store_path_for_test();
        let other = add_ssh_project(&store, SSH_HOST, &second);
        let refusing = Self {
            desktop: Arc::new(desktop),
            projects: [project, other],
            says,
        };
        refusing.change_host("hostname", hostname.into())?;
        Ok(refusing)
    }

    fn change_host(&self, setting: &str, value: serde_json::Value) -> anyhow::Result<()> {
        let store = self.desktop.session_service().ssh_store_path_for_test();
        let mut hosts: serde_json::Value = serde_json::from_slice(&std::fs::read(&store)?)?;
        hosts["hosts"][0][setting] = value;
        std::fs::write(&store, serde_json::to_vec(&hosts)?)?;
        Ok(())
    }

    /// Every read a window or a phone repeats, for both projects, and what they set off.
    async fn read(&self) {
        let sessions = self.desktop.session_service();
        for project in &self.projects {
            assert_eq!(sessions.read_layout(project, None).await, None);
            assert_eq!(sessions.read_view(project).await, None);
        }
        sessions.ssh_probe_settled_for_test(SSH_HOST).await;
    }

    fn logins(&self) -> usize {
        std::fs::read_to_string(self.says.with_extension("logins"))
            .map_or(0, |logins| logins.lines().count())
    }
}

/// A server that refuses the login can lock the person out: however often clients read, it is asked
/// once for all projects on it, and again only after a changed connection or an action of the person.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_reads_do_not_repeat_a_refused_login() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let refusal = "Permission denied (publickey).\n";
        let host = RefusingHost::new(&fixture, root.path(), "refusing", refusal)?;
        let sessions = host.desktop.session_service();
        host.read().await;
        assert_eq!(host.logins(), 1, "two projects, one login");
        assert_eq!(sessions.ssh_probe_for_test(SSH_HOST), Some((0, None)));
        sessions.end_ssh_probe_pause_for_test(SSH_HOST);
        host.read().await;
        assert_eq!(host.logins(), 1);

        host.change_host("port", 2222.into())?;
        host.read().await;
        assert_eq!(host.logins(), 2, "a changed connection is tried once");
        host.read().await;
        assert_eq!(host.logins(), 2);

        // The person gives the machine a password.
        let store = sessions.ssh_store_path_for_test();
        let mut with_password = ferryx_ssh::ipc_ssh::load_store(&store)
            .map_err(|error| anyhow::anyhow!("store: {}", error.message))?
            .hosts
            .remove(0);
        with_password.auth_method = crate::ssh::SshAuthMethod::Password;
        let request = DaemonRequest::SshPassword {
            host: with_password,
            password: Some(ferryx_ssh::password::Password::new("secret".into())),
        };
        let answer = send_request(&host.desktop, request).await?;
        anyhow::ensure!(matches!(answer, DaemonResponse::Pong), "{answer:?}");
        host.read().await;
        assert_eq!(host.logins(), 3);

        // Opening a worktree in both projects at once.
        let (first, second) = tokio::join!(
            sessions.read_current_layout(&host.projects[0], None),
            sessions.read_current_layout(&host.projects[1], None),
        );
        assert_eq!((first, second), (None, None));
        assert!((4..=5).contains(&host.logins()), "{}", host.logins());
        let refused = host.logins();
        host.read().await;
        assert_eq!(host.logins(), refused);

        std::fs::remove_file(&host.says)?;
        let opened = sessions.read_current_layout(&host.projects[0], None).await;
        assert_eq!(opened.expect("the machine answers").revision, 0);
        let other = sessions.read_layout(&host.projects[1], None).await;
        assert_eq!(other.expect("one answer serves both projects").revision, 0);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// What was known of a removed SSH host or project goes the next time a machine is asked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removed_ssh_hosts_and_projects_leave_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let refusal = "Permission denied (publickey).\n";
        let host = RefusingHost::new(&fixture, root.path(), "removed", refusal)?;
        let sessions = host.desktop.session_service();
        host.read().await;
        let only = |id: &str| std::collections::HashSet::from([id.to_owned()]);
        let known = (only(SSH_HOST), only(SSH_HOST));
        assert_eq!(sessions.ssh_probe_hosts_for_test(), known);

        let kept = format!("view:{}", host.projects[0]);
        let gone = [
            format!("host:{SSH_HOST}"),
            "view:ssh:gone".into(),
            r#"layout:["ssh:gone",null]"#.into(),
        ];
        let record = sessions
            .remote_sessions_path
            .with_file_name("plain_ssh_targets.json");
        for key in gone.iter().chain([&kept]) {
            crate::daemon::paired_ssh_panes::insert(&record, key, "")
                .map_err(|error| anyhow::anyhow!(error))?;
        }
        let other = "another-ssh-host";
        host.change_host("id", other.into())?;
        let store = sessions.ssh_store_path_for_test();
        let project = add_ssh_project(&store, other, root.path());
        assert_eq!(sessions.read_layout(&project, None).await, None);
        sessions.ssh_probe_settled_for_test(other).await;

        let known = (only(other), only(other));
        assert_eq!(sessions.ssh_probe_hosts_for_test(), known);
        let recorded = crate::daemon::paired_ssh_panes::load(&record)
            .map_err(|error| anyhow::anyhow!(error))?;
        assert_eq!(recorded.into_keys().collect::<Vec<_>>(), [kept]);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A machine that is only off is asked again by reads, less and less often.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_reads_ask_a_silent_machine_less_and_less_often() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let silence = "ssh: connect to host h port 22: No route to host\n";
        let host = RefusingHost::new(&fixture, root.path(), "silent", silence)?;
        let sessions = host.desktop.session_service();
        for (index, minutes) in [2, 4, 8, 16, 30, 30].into_iter().enumerate() {
            host.read().await;
            host.read().await;
            assert_eq!(host.logins(), index + 1);
            let pause = Duration::from_secs(minutes * 60);
            let expected = Some((index as u32 + 1, Some(pause)));
            assert_eq!(sessions.ssh_probe_for_test(SSH_HOST), expected);
            sessions.end_ssh_probe_pause_for_test(SSH_HOST);
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// Two desktops of one SSH target: the target holds the document under its own session ids, each
/// desktop reads its proxy ids, the local document seeds the target once, and a target that
/// stops answering leaves the last document readable and refuses writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_layout_is_served_by_the_target_with_ids_translated_both_ways() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (first, ssh_id) = ssh_desktop(&fixture, &root.path().join("first"), &workspace);
        let (second, _) = ssh_desktop(&fixture, &root.path().join("second"), &workspace);
        let target = fixture.host.session_service();

        // Two sessions running on the target. The first desktop already shows one of them, in a
        // document it kept before the target had one.
        let create = || async {
            let created = MachineClient::new()
                .execute(
                    &fixture.paired_service,
                    OperationRequest {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        operation: Operation::CreateSession {
                            request: m::CreateSessionRequest {
                                request_id: uuid::Uuid::new_v4().to_string(),
                                workspace_id: remote_id.clone(),
                                worktree: None,
                                worktree_path: None,
                                cols: 80,
                                rows: 24,
                                inherit_from_session_id: None,
                                cwd_relative: None,
                                startup: m::Startup::Shell,
                                shell: None,
                                opener: None,
                            },
                        },
                    },
                )
                .await
                .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
            match created.result {
                OperationResult::CreateSession(session) => Ok(session),
                other => anyhow::bail!("expected a session, got {other:?}"),
            }
        };
        let shown = create().await?;
        let unseen = create().await?;
        let own = Descriptor {
            host_id: host.host_id.clone(),
            generation: host.generation,
            target: shown.target.clone(),
            after_sequence: None,
        };
        let proxy = first
            .terminal_service()
            .paired()
            .install(
                Proxy::new(own.clone(), first.terminal_service().output_hub().clone()).unwrap(),
            )
            .unwrap();
        first
            .session_service()
            .record_ssh_paired_pane_for_test(&proxy, &ssh_id);
        first
            .session_service()
            .put_layout_for(&ssh_id, None, 0, one_leaf(&proxy))
            .await
            .map_err(|error| anyhow::anyhow!("local put: {error:?}"))?;
        second
            .session_service()
            .put_layout_for(&ssh_id, None, 0, Vec::new())
            .await
            .map_err(|error| anyhow::anyhow!("local put: {error:?}"))?;

        let seeded = first
            .session_service()
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        assert_eq!(leaf_session(&seeded), proxy);
        assert_eq!(seeded.revision, 1);
        let held = target.layout_for(&remote_id, None);
        assert_eq!(leaf_session(&held), own.target.session_id);
        let other = second
            .session_service()
            .read_current_layout(&ssh_id, None)
            .await
            .expect("the target answers");
        // This desktop kept another document at the target's revision, so the target's was raised.
        assert_eq!(other.revision, 2);
        assert_eq!(leaf_session(&other), proxy);

        // The target now shows a session this desktop has no pane for.
        let restored = &unseen.target.session_id;
        target
            .put_layout_for(&remote_id, None, 2, one_leaf(restored))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let moved = second
            .session_service()
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        let opened = leaf_session(&moved).to_owned();
        assert_eq!(
            second
                .terminal_service()
                .paired()
                .descriptor(&opened)
                .expect("proxy of the new session")
                .target,
            unseen.target
        );
        second
            .session_service()
            .write_layout(&ssh_id, None, moved.revision, one_leaf(&opened))
            .await
            .map_err(|error| anyhow::anyhow!("forwarded put: {error:?}"))?;
        let held = target.layout_for(&remote_id, None);
        assert_eq!(held.revision, 4);
        assert_eq!(leaf_session(&held), restored);
        // A client that lost that answer sends the edit again: it is not applied a second time.
        second
            .session_service()
            .write_layout(&ssh_id, None, moved.revision, one_leaf(&opened))
            .await
            .expect_err("the base is stale once the edit is applied");
        assert_eq!(target.layout_for(&remote_id, None), held);

        // A session with no pane here yet reads as a pending leaf, is described, and is written
        // back under the target's own id. No new target revision is needed to see it change.
        let held = target.layout_for(&remote_id, None);
        target
            .put_layout_for(&remote_id, None, held.revision, one_leaf("not-started"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let waiting = second
            .session_service()
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        let pending = leaf_session(&waiting).to_owned();
        assert_ne!(pending, "not-started");
        assert!(pending.starts_with("ssh-pending:"));
        second
            .session_service()
            .write_layout(&ssh_id, None, waiting.revision, waiting.tabs.clone())
            .await
            .map_err(|error| anyhow::anyhow!("forwarded put: {error:?}"))?;
        assert_eq!(
            leaf_session(&target.layout_for(&remote_id, None)),
            "not-started"
        );
        let held = target.layout_for(&remote_id, None);
        target
            .put_layout_for(&remote_id, None, held.revision, one_leaf(restored))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        second
            .session_service()
            .write_layout(&ssh_id, None, 0, Vec::new())
            .await
            .expect_err("a stale write only refreshes the document");

        fixture
            .host
            .configure_gateway(crate::remote::state::RemoteGatewayConfig {
                mode: crate::remote::state::RemoteNetworkMode::Off,
                port: 0,
                relay_url: None,
                ..Default::default()
            })
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let cached = second
            .session_service()
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        assert_eq!(cached.revision, 7);
        assert_eq!(leaf_session(&cached), opened);
        // The kept copy is not an answer to a read that must be current.
        assert!(second
            .session_service()
            .read_current_layout(&ssh_id, None)
            .await
            .is_none());
        let held = target.layout_for(&remote_id, None);
        assert!(matches!(
            second
                .session_service()
                .write_layout(&ssh_id, None, 7, Vec::new())
                .await,
            Err(crate::daemon::session_service::LayoutPutError::Unavailable)
        ));
        // Neither the target nor the copy kept here took the edit.
        assert_eq!(target.layout_for(&remote_id, None), held);
        assert_eq!(second.session_service().layout_for(&ssh_id, None), cached);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The target restarts between two layout reads: the second names its pane under a replacement id.
/// The leaf keeps its place and moves to the replacement, and a pane the target closed is gone.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_layout_moves_a_pane_its_target_restored_between_two_reads() {
    use crate::daemon::pane_continuity::store::PaneState;
    use crate::daemon::protocol::PaneContinuityState;
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: host.host_id.clone(),
                    generation: host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: remote_id.clone(),
                            worktree: None,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: None,
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(closed) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };
        let closed_id = closed.target.session_id.clone();

        // The target still names the pane the restart will lose, next to one it will close.
        let target = fixture.host.session_service();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        target.set_test_shell_command(command);
        let record = processless_record(
            "lost-pane",
            &remote_id,
            &workspace,
            PaneState::Running,
            PaneContinuityState::None,
        );
        target
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(record.session_id.clone(), record);
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        let mut tabs = one_leaf("lost-pane");
        let mut other = one_leaf(&closed_id).remove(0);
        other.id = "closed-tab".into();
        tabs.push(other);
        target
            .put_layout_for(&remote_id, None, 0, tabs)
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;

        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let terminal = desktop.terminal_service();
        let mut lost = closed.target.clone();
        lost.session_id = "lost-pane".into();
        let old = terminal
            .paired()
            .install(
                Proxy::new(
                    Descriptor {
                        host_id: host.host_id.clone(),
                        generation: host.generation,
                        target: lost,
                        after_sequence: None,
                    },
                    terminal.output_hub().clone(),
                )
                .unwrap(),
            )
            .unwrap();
        let sessions = desktop.session_service();
        sessions.record_ssh_paired_pane_for_test(&old, &ssh_id);

        let before = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        assert_eq!(before.tabs.len(), 2);
        assert_eq!(leaf_session(&before), old);

        // The restarted target restores the lost pane, and then closes the other one.
        target.plan_pane_recovery(false, None).await;
        target.settle_pending_restores().await;
        Arc::clone(target).run_pane_restores().await;
        target
            .close_with(&closed_id, true)
            .await
            .map_err(|error| anyhow::anyhow!("target close: {error}"))?;
        assert!(target.remove_panes_of(vec![closed_id.clone()]).await);
        let held = target.layout_for(&remote_id, None);
        let replacement = leaf_session(&held).to_owned();
        assert_ne!(replacement, "lost-pane");

        let after = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        assert_eq!(after.tabs.len(), 1, "{:?}", after.tabs);
        assert_eq!(after.tabs[0].id, "tab");
        let current = leaf_session(&after).to_owned();
        assert!(matches!(
            after.tabs[0].pane_tree.as_ref(),
            Some(m::SharedPane::Leaf { leaf_id, .. }) if leaf_id == "leaf"
        ));
        assert_ne!(current, old);
        assert_eq!(
            sessions.durable_ssh_aliases_for_test(),
            std::collections::BTreeMap::from([(old.clone(), current.clone())])
        );
        assert_eq!(
            terminal
                .paired()
                .descriptor(&current)
                .expect("proxy of the replacement")
                .target
                .session_id,
            replacement
        );
        assert!(terminal.paired().descriptor(&old).is_none());
        let proxies = terminal
            .paired()
            .list()
            .into_iter()
            .filter_map(|id| terminal.paired().descriptor(&id))
            .filter(|descriptor| descriptor.target.session_id == replacement)
            .count();
        assert_eq!(proxies, 1);
        let records = sessions.durable_ssh_panes_for_test();
        assert_eq!(records.get(&current), Some(&ssh_id));
        assert!(!records.contains_key(&old));

        let again = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        assert_eq!(again, after);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

fn processless_record(
    session_id: &str,
    workspace_id: &str,
    cwd: &Path,
    state: crate::daemon::pane_continuity::store::PaneState,
    continuity: crate::daemon::protocol::PaneContinuityState,
) -> crate::daemon::pane_continuity::store::PaneRecord {
    use crate::daemon::pane_continuity::store::{PaneContinuity, PaneKind, PaneRecord};
    PaneRecord {
        session_id: session_id.into(),
        workspace_id: workspace_id.into(),
        worktree: None,
        cwd: cwd.to_string_lossy().into_owned(),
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
        client_request_id: format!("{session_id}-request"),
        processes: Vec::new(),
        state,
        continuity: PaneContinuity {
            state: continuity,
            reason: (continuity == crate::daemon::protocol::PaneContinuityState::Failed)
                .then(|| "spawnFailed".into()),
        },
        attempts: 0,
        last_attempt_at_ms: None,
        replacement_id: None,
        recovered_from: None,
        exit_code: None,
        reason: None,
        updated_at_ms: 1,
        shell: None,
    }
}

fn continuity_of(
    response: Option<crate::daemon::protocol::DaemonResponse>,
) -> crate::daemon::protocol::PaneContinuity {
    match response {
        Some(crate::daemon::protocol::DaemonResponse::DescribeSessionOk { session, .. }) => {
            assert!(!session.running);
            session.continuity.expect("continuity")
        }
        other => panic!("expected a listed pane without a process, got {other:?}"),
    }
}

/// A target pane without a process: restoring ones get their pane once the target starts them,
/// with no new layout revision; failed ones show their reason and can be retried from here.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_layout_follows_a_target_pane_that_has_no_process_yet() {
    use crate::daemon::pane_continuity::store::PaneState;
    use crate::daemon::protocol::PaneContinuityState;
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        let sessions = desktop.session_service();
        sessions.set_ssh_pending_recheck_for_test(Duration::from_millis(10));
        let target = fixture.host.session_service();
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        target.set_test_shell_command(command);

        let lost = processless_record(
            "lost-pane",
            &remote_id,
            &workspace,
            PaneState::Running,
            PaneContinuityState::None,
        );
        target
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(lost.session_id.clone(), lost);
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        target
            .put_layout_for(&remote_id, None, 0, one_leaf("lost-pane"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        target.plan_pane_recovery(false, None).await;

        let restoring = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        let pending = leaf_session(&restoring).to_owned();
        assert!(pending.starts_with("ssh-pending:"), "{pending}");
        assert_eq!(
            continuity_of(sessions.processless_details_for_test(&pending)).state,
            PaneContinuityState::Restoring
        );
        let target_revision = target.layout_for(&remote_id, None).revision;
        let waiting = sessions.await_layout(
            &ssh_id,
            None,
            restoring.revision,
            std::slice::from_ref(&pending),
            Duration::from_secs(20),
        );
        let (started, ()) = tokio::join!(waiting, async {
            target.settle_pending_restores().await;
            Arc::clone(target).run_pane_restores().await;
        });
        let started = started.expect("a linked machine");
        assert_eq!(started.revision, restoring.revision);
        assert_eq!(
            target.layout_for(&remote_id, None).revision,
            target_revision
        );
        assert!(!leaf_session(&started).starts_with("ssh-pending:"));
        assert!(sessions.processless_details_for_test(&pending).is_none());
        // A client that was away while another one saw the rename still holds the pending leaf.
        let late = sessions
            .await_layout(
                &ssh_id,
                None,
                restoring.revision,
                std::slice::from_ref(&pending),
                Duration::from_secs(20),
            )
            .await;
        assert_eq!(late.as_ref(), Some(&started));
        // One that holds the renamed document waits for the next change.
        let current = sessions.await_layout(
            &ssh_id,
            None,
            started.revision,
            &[],
            Duration::from_secs(20),
        );
        let held = target.layout_for(&remote_id, None);
        let mut relabelled = held.tabs.clone();
        relabelled[0].label = "renamed".into();
        let (woken, changed) = tokio::join!(
            current,
            target.put_layout_for(&remote_id, None, held.revision, relabelled)
        );
        changed.map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        // An answer given at once would still carry the revision the client holds.
        assert!(woken.expect("a linked machine").revision > started.revision);

        let failed = processless_record(
            "failed-pane",
            &remote_id,
            &workspace,
            PaneState::NotRunning,
            PaneContinuityState::Failed,
        );
        target
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(failed.session_id.clone(), failed);
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        let held = target.layout_for(&remote_id, None);
        target
            .put_layout_for(&remote_id, None, held.revision, one_leaf("failed-pane"))
            .await
            .map_err(|error| anyhow::anyhow!("target put: {error:?}"))?;
        let shown = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        let pending = leaf_session(&shown).to_owned();
        let continuity = continuity_of(sessions.processless_details_for_test(&pending));
        assert_eq!(continuity.state, PaneContinuityState::Failed);
        assert_eq!(continuity.reason.as_deref(), Some("spawnFailed"));

        let mut news = LayoutNews::of(sessions);
        news.heard(sessions).await;
        sessions
            .retry_pane_restore(&pending)
            .await
            .map_err(|error| anyhow::anyhow!("retry: {error:?}"))?;
        // The stored document is the same, but it reads differently now.
        assert_eq!(news.heard(sessions).await, [LayoutNews::read_again()]);
        let opened = sessions
            .read_layout(&ssh_id, None)
            .await
            .expect("a linked machine");
        assert!(!leaf_session(&opened).starts_with("ssh-pending:"));
        assert!(desktop
            .terminal_service()
            .paired()
            .descriptor(leaf_session(&opened))
            .is_some());
        assert!(sessions.processless_details_for_test(&pending).is_none());
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// An SSH host whose commands run on this machine: `ssh` is a script that answers for its name only.
#[cfg(unix)]
const LOCAL_SSH_HOSTNAME: &str = "ssh-worktree-target.invalid";

/// Returns the folder of the script. A host `<name>.LOCAL_SSH_HOSTNAME` refuses every connection with
/// the text of a file `<host>.says` there, one line in `<host>.logins` each, until that file is gone.
#[cfg(unix)]
fn run_ssh_commands_here() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let program = ferryx_ssh::exec::SSH_PROGRAM_FOR_TEST.get_or_init(|| {
        // Every test of the process shares the script, so it is never removed.
        let script = tempfile::tempdir().unwrap().keep().join("ssh");
        let text = r#"#!/bin/sh
socket=
for arg; do
  case "$arg" in ControlPath=*) socket=${arg#ControlPath=} ;; esac
done
case "$1" in
  -M) : > "$socket"; exit 0 ;;
  -O) exit 0 ;;
esac
while [ $# -gt 2 ]; do shift; done
says="${0%/*}/$1.says"
if [ -f "$says" ]; then
  echo login >> "${0%/*}/$1.logins"
  cat "$says" >&2
  exit 255
fi
case "$1" in HOST|*.HOST) ;; *) exit 255 ;; esac
# A Ferryx installed on the machine that runs the test is none of the test host's.
exec sh -c "$(printf '%s' "$2" | sed 's/ferryx-cli/ferryx-cli-of-no-test/g')"
"#;
        std::fs::write(&script, text.replace("HOST", LOCAL_SSH_HOSTNAME)).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    });
    Path::new(program).parent().unwrap().to_path_buf()
}

/// The worktree `feat` of an SSH project, and the phone's route on the desktop that shows it.
#[cfg(unix)]
struct SshCheckout {
    host: crate::paired_host::inventory::HostView,
    desktop: DaemonServer,
    ssh_id: String,
    remote_id: String,
    path: std::path::PathBuf,
    url: String,
    token: String,
}

#[cfg(unix)]
impl SshCheckout {
    async fn new(fixture: &Fixture, root: &Path) -> anyhow::Result<Self> {
        run_ssh_commands_here();
        let repo = ssh_target_project(root);
        let git = |args: &[&str]| -> anyhow::Result<()> {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()?;
            anyhow::ensure!(done.status.success(), "git {args:?}: {done:?}");
            Ok(())
        };
        git(&["init", "-q", "-b", "main"])?;
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
        ])?;
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &repo).await?;
        // Named like the host's own desktop names one, so the host can open sessions in it.
        let path = repo.join(format!(".ferryx-worktrees/{remote_id}/feat"));
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            &format!("ferryx/{remote_id}/feat"),
            &path.to_string_lossy(),
        ])?;
        // The host stays unlinked: its layouts are the ones this desktop saved.
        let (desktop, ssh_id) = ssh_desktop(fixture, &root.join("phone-desktop"), &repo);
        let store = desktop.session_service().ssh_store_path_for_test();
        let hosts = std::fs::read_to_string(&store)?;
        std::fs::write(&store, hosts.replace("target.invalid", LOCAL_SSH_HOSTNAME))?;

        let state = Arc::clone(desktop.remote_state());
        *state.ssh_store_path.write() = Some(store);
        let pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let (token, _) = state
            .auth_manager
            .exchange_pairing_code(&pin, "phone")
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!(
            "http://{}/api/v1/workspace/ssh-worktrees",
            listener.local_addr()?
        );
        let router = crate::remote::server::create_remote_router(state);
        tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self {
            host,
            desktop,
            ssh_id,
            remote_id,
            path,
            url,
            token,
        })
    }

    /// A pane of the project on `target`, as a restart of this daemon leaves it: nothing but its
    /// descriptor and the project it belongs to.
    async fn restarted_pane(&self, target: m::RemoteTerminalTarget) -> anyhow::Result<String> {
        let terminal = self.desktop.terminal_service();
        let proxy = Proxy::new(
            Descriptor {
                host_id: self.host.host_id.clone(),
                generation: self.host.generation,
                target,
                after_sequence: None,
            },
            terminal.output_hub().clone(),
        )
        .map_err(|error| anyhow::anyhow!("proxy: {error:?}"))?;
        let id = terminal
            .paired()
            .install(proxy)
            .map_err(anyhow::Error::msg)?;
        let sessions = self.desktop.session_service();
        sessions.record_ssh_paired_pane_for_test(&id, &self.ssh_id);
        terminal
            .paired()
            .detach(&id)
            .await
            .map_err(anyhow::Error::msg)?;
        sessions.forget_in_memory_ownership_for_test(&id);
        Ok(id)
    }

    /// A terminal this desktop opened in the checkout: the host knows its folder, not its worktree.
    async fn terminal_in_folder(&self, fixture: &Fixture) -> anyhow::Result<(String, String)> {
        let folder = format!(".ferryx-worktrees/{}/feat", self.remote_id);
        let target = self.terminal(fixture, Some(&folder), None).await?;
        let remote = target.session_id.clone();
        Ok((self.restarted_pane(target).await?, remote))
    }

    async fn terminal(
        &self,
        fixture: &Fixture,
        cwd: Option<&str>,
        worktree: Option<m::WorktreeIdentity>,
    ) -> anyhow::Result<m::RemoteTerminalTarget> {
        let created = MachineClient::new()
            .execute(
                &fixture.paired_service,
                OperationRequest {
                    host_id: self.host.host_id.clone(),
                    generation: self.host.generation,
                    operation: Operation::CreateSession {
                        request: m::CreateSessionRequest {
                            request_id: uuid::Uuid::new_v4().to_string(),
                            workspace_id: self.remote_id.clone(),
                            worktree,
                            worktree_path: None,
                            cols: 80,
                            rows: 24,
                            inherit_from_session_id: None,
                            cwd_relative: cwd.map(str::to_owned),
                            startup: m::Startup::Shell,
                            shell: None,
                            opener: None,
                        },
                    },
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("create session: {error:?}"))?;
        let OperationResult::CreateSession(session) = created.result else {
            anyhow::bail!("expected a session, got {:?}", created.result);
        };
        Ok(session.target)
    }

    async fn answer(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<(u16, serde_json::Value)> {
        let response = request.bearer_auth(&self.token).send().await?;
        let status = response.status().as_u16();
        let body = response.text().await?;
        Ok((status, serde_json::from_str(&body).unwrap_or_default()))
    }

    async fn status(&self) -> anyhow::Result<(u16, serde_json::Value)> {
        let client = reqwest::Client::builder().no_proxy().build()?;
        let query = [
            ("workspaceId", self.ssh_id.as_str()),
            ("wsId", self.remote_id.as_str()),
            ("slug", "feat"),
        ];
        self.answer(client.get(format!("{}/status", self.url)).query(&query))
            .await
    }

    async fn delete(&self, named: &[&str]) -> anyhow::Result<(u16, serde_json::Value)> {
        let client = reqwest::Client::builder().no_proxy().build()?;
        let body = serde_json::json!({
            "workspaceId": self.ssh_id,
            "wsId": self.remote_id,
            "slug": "feat",
            "destructive": false,
            "sessionIds": named,
        });
        self.answer(client.delete(&self.url).body(body.to_string()))
            .await
    }
}

/// Two restarted panes hold the checkout. The status names both and no pane elsewhere, a delete
/// that names one of them ends none, and the confirmed one ends exactly those two.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_phones_ssh_delete_names_and_ends_every_pane_after_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let checkout = SshCheckout::new(&fixture, root.path()).await?;
        let (first, first_remote) = checkout.terminal_in_folder(&fixture).await?;
        let (second, second_remote) = checkout.terminal_in_folder(&fixture).await?;
        let target = checkout.terminal(&fixture, None, None).await?;
        let elsewhere_remote = target.session_id.clone();
        let elsewhere = checkout.restarted_pane(target).await?;
        let running = || fixture.host.terminal_service().list_sessions();

        let (status, shown) = checkout.status().await?;
        anyhow::ensure!(status == 200, "{status}: {shown}");
        let mut named: Vec<&str> = shown["liveSessionIds"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|id| id.as_str())
            .collect();
        named.sort_unstable();
        let mut inside = [first.as_str(), second.as_str()];
        inside.sort_unstable();
        assert_eq!(named, inside);
        assert_eq!(shown["elsewhereSessionIds"], serde_json::json!([]));

        let (status, refused) = checkout.delete(&[&first]).await?;
        assert_eq!(status, 409, "{refused}");
        assert_eq!(refused["error"]["code"], "WORKTREE_PANES_CHANGED");
        for remote in [&first_remote, &second_remote, &elsewhere_remote] {
            assert!(running().contains(remote), "a refused delete ended a pane");
        }
        assert!(checkout.path.is_dir());

        let (status, body) = checkout.delete(&named).await?;
        assert_eq!(status, 204, "{body}");
        assert!(!checkout.path.exists());
        let left = running();
        assert!(!left.contains(&first_remote) && !left.contains(&second_remote));
        assert!(left.contains(&elsewhere_remote));
        let paired = checkout.desktop.terminal_service();
        assert!(paired.paired().descriptor(&elsewhere).is_some());
        let durable = checkout
            .desktop
            .session_service()
            .durable_ssh_panes_for_test();
        assert_eq!(durable.keys().collect::<Vec<_>>(), [&elsewhere]);
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The host's own desktop opened a terminal in its worktree, and another there still waits for its
/// restore. The host lists both with a folder relative to that worktree.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_phones_ssh_delete_places_panes_the_host_opened_in_its_own_worktree() {
    use crate::daemon::pane_continuity::store::PaneState;
    use crate::daemon::protocol::PaneContinuityState;

    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let checkout = SshCheckout::new(&fixture, root.path()).await?;
        let identity = m::WorktreeIdentity {
            ws_id: checkout.remote_id.clone(),
            slug: "feat".into(),
        };
        let running = checkout.terminal(&fixture, None, Some(identity)).await?;
        let mut waiting = processless_record(
            "waiting-pane",
            &checkout.remote_id,
            &checkout.path,
            PaneState::NotRunning,
            PaneContinuityState::Restoring,
        );
        waiting.worktree = Some(crate::worktree::WorktreeIdentity {
            ws_id: checkout.remote_id.clone(),
            slug: "feat".into(),
        });
        fixture
            .host
            .session_service()
            .pane_continuity
            .update_records(move |file| {
                file.records.insert(waiting.session_id.clone(), waiting);
                Ok::<_, std::convert::Infallible>(())
            })
            .await??;
        let mut target = running.clone();
        target.session_id = "waiting-pane".into();
        let restoring = checkout.restarted_pane(target).await?;
        let remote = running.session_id.clone();
        let live = checkout.restarted_pane(running).await?;

        let (status, shown) = checkout.status().await?;
        anyhow::ensure!(status == 200, "{status}: {shown}");
        let named = shown["liveSessionIds"].as_array().unwrap();
        assert_eq!(named.len(), 2, "{shown}");
        for pane in [&live, &restoring] {
            assert!(named.contains(&pane.as_str().into()), "{shown}");
        }

        let (status, body) = checkout.delete(&[&live, &restoring]).await?;
        assert_eq!(status, 204, "{body}");
        assert!(!checkout.path.exists());
        assert!(!fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// The host is gone when the delete ends the pane that holds the checkout: the close stays saved,
/// and the answer says that it is not confirmed instead of blaming another computer.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_phones_ssh_delete_says_when_the_host_has_not_confirmed_a_close() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let checkout = SshCheckout::new(&fixture, root.path()).await?;
        let (pane, remote) = checkout.terminal_in_folder(&fixture).await?;
        let sessions = checkout.desktop.session_service();
        // The saved layout places the pane once its host lists nothing.
        sessions
            .put_layout_for(&checkout.ssh_id, Some("wt:feat"), 0, one_leaf(&pane))
            .await
            .map_err(|error| anyhow::anyhow!("layout: {error:?}"))?;
        let listed = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout.path)
            .args(["worktree", "list", "--porcelain"])
            .output()?;
        let listed = String::from_utf8(listed.stdout)?;
        anyhow::ensure!(
            listed.contains(&format!("locked ferryx:{remote}")),
            "{listed}"
        );
        set_host_online(&fixture, false).await?;

        let (status, body) =
            tokio::time::timeout(Duration::from_secs(60), checkout.delete(&[&pane])).await??;

        assert_eq!(status, 409, "{body}");
        assert_eq!(body["error"]["code"], "WORKTREE_PANES_CLOSING", "{body}");
        assert!(checkout.path.is_dir());
        assert_eq!(sessions.close_intents().await.len(), 1);
        assert!(fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&remote));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// A pane whose host answers nothing refuses the delete before anything is closed, until the
/// saved layout tells which worktree it was in.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_phones_ssh_delete_refuses_while_a_panes_folder_is_unknown() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let mut checkout = SshCheckout::new(&fixture, root.path()).await?;
        let (known, known_remote) = checkout.terminal_in_folder(&fixture).await?;
        let reachable = std::mem::replace(
            &mut checkout.host.host_id,
            "https://relay.invalid/host/forgotten".into(),
        );
        let lost = checkout
            .restarted_pane(m::RemoteTerminalTarget {
                machine_id: "forgotten".into(),
                daemon_epoch: crate::scoped_contracts::Epoch(1),
                session_id: uuid::Uuid::new_v4().to_string(),
            })
            .await?;
        checkout.host.host_id = reachable;

        for (status, body) in [
            checkout.status().await?,
            checkout.delete(&[&known, &lost]).await?,
        ] {
            assert_eq!(status, 409, "{body}");
            assert_eq!(body["error"]["code"], "WORKTREE_PANES_UNKNOWN");
        }
        assert!(checkout.path.is_dir());
        assert!(fixture
            .host
            .terminal_service()
            .list_sessions()
            .contains(&known_remote));
        let sessions = checkout.desktop.session_service();
        assert_eq!(sessions.durable_ssh_panes_for_test().len(), 2);

        sessions
            .put_layout_for(&checkout.ssh_id, Some("wt:feat"), 0, one_leaf(&lost))
            .await
            .map_err(|error| anyhow::anyhow!("layout: {error:?}"))?;
        let (status, shown) = checkout.status().await?;
        assert_eq!(status, 200, "{shown}");
        let named = shown["liveSessionIds"].as_array().unwrap();
        assert_eq!(named.len(), 2, "{shown}");
        assert!(named.contains(&lost.as_str().into()) && named.contains(&known.as_str().into()));
        Ok::<_, anyhow::Error>(())
    }
    .await;

    fixture.close().await;
    outcome.unwrap();
}

/// What its machine answers is kept for when it does not answer, also after the project was removed
/// and added again.
#[tokio::test]
async fn an_ssh_project_added_again_is_kept_here_again() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let outcome = async {
        let host = fixture.pair().await?;
        register_workspace(&fixture.host_state, &workspace).await?;
        let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;
        let sessions = desktop.session_service();
        let slug = Some("wt:feat");
        let mut tabs = one_leaf("");
        tabs[0].id = "t".into();
        let read = sessions.read_layout(&ssh_id, slug).await.expect("linked");
        sessions
            .write_layout(&ssh_id, slug, read.revision, tabs.clone())
            .await
            .map_err(|error| anyhow::anyhow!("put: {error:?}"))?;
        sessions
            .handle_unregister_workspace(&ssh_id)
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
        // The same host and folder give the same id, and the project is in the store again.
        let read = sessions.read_layout(&ssh_id, slug).await.expect("linked");
        let mut more = tabs.clone();
        more[0].id = "u".into();
        let put = sessions
            .write_layout(&ssh_id, slug, read.revision, more)
            .await;
        sessions.read_layout(&ssh_id, slug).await;
        let kept = sessions.layout_for(&ssh_id, slug).tabs.len();
        anyhow::ensure!(kept == 1, "nothing is kept here any more");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    fixture.close().await;
    outcome.unwrap();
}

/// The daemon removes an SSH project before the list of SSH projects drops it. A window that writes
/// in between must not undo the removal.
#[tokio::test]
async fn a_write_before_an_ssh_project_is_off_its_list_does_not_undo_the_removal() {
    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
    let sessions = desktop.session_service();
    let mut tabs = one_leaf("");
    tabs[0].id = "t".into();
    sessions.handle_unregister_workspace(&ssh_id).await.unwrap();
    let listed = sessions
        .put_layout_for(&ssh_id, Some("main"), 0, tabs.clone())
        .await;
    assert_eq!(listed.unwrap().revision, 1);

    let store = sessions.ssh_store_path_for_test();
    crate::ssh::projects::unregister(&store, &ssh_id).unwrap();
    let late = sessions
        .put_layout_for(&ssh_id, Some("main"), 1, tabs)
        .await;
    assert!(late.is_err());
    fixture.close().await;
}

/// A linked SSH target's layout announcements are translated onto `remote_event_tx` for the
/// desktop's `ssh:` project: `main` passes through, a target-owned `wt:<slug>` becomes the
/// `ext:<digest>` of its path, and a desktop-owned worktree translates back to `wt:<slug>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linked_ssh_target_layout_announcements_reach_desktop_remote_events() {
    async fn next_remote_event(
        events: &mut tokio::sync::broadcast::Receiver<crate::daemon::protocol::DaemonRemoteEvent>,
        expected_event: &str,
        expected_payload: serde_json::Value,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(event)
                        if event.event == expected_event && event.payload == expected_payload =>
                    {
                        return Ok(());
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        anyhow::bail!("remote_event_tx closed before {expected_event}");
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!("timed out waiting for {expected_event}: {expected_payload}")
        })?
    }

    let root = tempfile::tempdir().unwrap();
    let workspace = ssh_target_project(root.path());
    let fixture = Fixture::new(root.path()).await.unwrap();
    let (desktop, ssh_id) = ssh_desktop(&fixture, &root.path().join("viewer"), &workspace);
    let desktop = Arc::new(desktop);
    let outcome = async {
        let host = fixture.pair().await?;
        let remote_id = register_workspace(&fixture.host_state, &workspace).await?;
        fixture
            .paired_service
            .adopt_verified_ssh_link(host.host_id.clone(), host.generation, SSH_HOST.into())
            .await
            .map_err(|error| anyhow::anyhow!("link: {}", error.code))?;

        let platform = if cfg!(windows) {
            crate::ssh::runtime::RemotePlatform::Windows
        } else {
            crate::ssh::runtime::RemotePlatform::Posix
        };
        let repo_root = workspace.to_string_lossy();
        let repo_root = repo_root.strip_prefix(r"\\?\").unwrap_or(&repo_root);
        let target_wt_path =
            crate::ssh::worktree::remote_worktree_path(platform, repo_root, &remote_id, "feat");
        let expected_target_wt =
            ferryx_foundation::worktree_naming::worktree_layout_key(&target_wt_path, &ssh_id);
        assert!(expected_target_wt.starts_with("ext:"));

        let sessions = desktop.session_service();
        let main_read = sessions
            .read_layout(&ssh_id, Some("main"))
            .await
            .expect("linked main");
        assert_eq!(main_read.revision, 0);
        let own_read = sessions
            .read_layout(&ssh_id, Some("wt:feat"))
            .await
            .expect("linked desktop worktree");
        assert_eq!(own_read.revision, 0);
        let target_wt_read = sessions
            .read_layout(&ssh_id, Some(&expected_target_wt))
            .await
            .expect("linked target worktree");
        assert_eq!(target_wt_read.revision, 0);

        let mut events = sessions.remote_event_tx.subscribe();
        desktop.start_paired_fleet();
        next_remote_event(
            &mut events,
            crate::paired_host::fleet_watcher::PAIRED_WORKSPACE_LAYOUT_CHANGED_EVENT,
            serde_json::json!({ "hostId": host.host_id, "workspaceId": null }),
        )
        .await?;

        let named = |id: &str| {
            let mut tabs = one_leaf("");
            tabs[0].id = id.into();
            tabs
        };
        let target = fixture.host.session_service();

        let main_put = target
            .put_layout_for(&remote_id, Some("main"), 0, named("main-tab"))
            .await
            .map_err(|error| anyhow::anyhow!("target main put: {error:?}"))?;
        next_remote_event(
            &mut events,
            "workspace_layout_changed",
            serde_json::json!({
                "workspaceId": ssh_id,
                "worktreeKey": "main",
                "revision": main_put.revision.to_string(),
            }),
        )
        .await?;

        let target_wt_put = target
            .put_layout_for(&remote_id, Some("wt:feat"), 0, named("target-wt"))
            .await
            .map_err(|error| anyhow::anyhow!("target wt put: {error:?}"))?;
        next_remote_event(
            &mut events,
            "workspace_layout_changed",
            serde_json::json!({
                "workspaceId": ssh_id,
                "worktreeKey": expected_target_wt,
                "revision": target_wt_put.revision.to_string(),
            }),
        )
        .await?;

        let desktop_wt_wire = ssh_worktree_digest(&workspace, &ssh_id, "feat");
        let desktop_wt_put = target
            .put_layout_for(&remote_id, Some(&desktop_wt_wire), 0, named("desktop-wt"))
            .await
            .map_err(|error| anyhow::anyhow!("desktop wt put: {error:?}"))?;
        next_remote_event(
            &mut events,
            "workspace_layout_changed",
            serde_json::json!({
                "workspaceId": ssh_id,
                "worktreeKey": "wt:feat",
                "revision": desktop_wt_put.revision.to_string(),
            }),
        )
        .await?;

        Ok::<_, anyhow::Error>(())
    }
    .await;

    if let Some(fleet) = desktop.paired_fleet() {
        fleet.stop();
    }
    fixture.close().await;
    outcome.unwrap();
}
