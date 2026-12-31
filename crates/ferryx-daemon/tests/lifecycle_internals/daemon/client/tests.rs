use super::*;
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, DaemonStreamMessage, DAEMON_PROTOCOL_VERSION,
};

async fn tunnel_capability_exchange(
    server: Arc<DaemonServer>,
    paired: bool,
    requests: Vec<DaemonRequest>,
) -> Vec<DaemonResponse> {
    // A bound UDS and a real dispatch loop, not a fabricated handshake response.
    let directory = tempdir().unwrap();
    let socket = directory.path().join("tunnels.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let serving = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        if paired {
            server.handle_paired_client(stream).await;
        } else {
            server.handle_unix_client(stream).await;
        }
    });
    let exchange = async {
        let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut responses = Vec::new();
        for request in requests {
            let mut bytes = serde_json::to_vec(&request).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
            writer.flush().await.unwrap();
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            responses.push(serde_json::from_str(&line).unwrap());
        }
        drop(writer);
        drop(reader);
        serving.await.unwrap();
        responses
    };
    tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .unwrap()
}

fn tunnel_handshake_requests() -> Vec<DaemonRequest> {
    vec![
        DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        },
        DaemonRequest::GetCapabilities,
    ]
}

fn assert_tunnel_capabilities(responses: &[DaemonResponse], expected: bool) {
    assert_eq!(responses.len(), 2);
    for response in responses {
        let capabilities = match response {
            DaemonResponse::HandshakeOk { capabilities, .. }
            | DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
            response => panic!("Unexpected capability reply: {response:?}"),
        };
        assert_eq!(
            capabilities
                .iter()
                .any(|c| c == crate::daemon::protocol::SSH_TUNNEL_CAPABILITY),
            expected
        );
        for prior in ["sshPasswordV1", "dagStreamingV1"] {
            assert!(capabilities.iter().any(|c| c == prior), "missing {prior}");
        }
    }
}

#[tokio::test]
async fn ssh_tunnel_capability_advertised_locally_only() {
    use crate::daemon::protocol::SSH_TUNNEL_CAPABILITY;
    use crate::daemon::server::{capability_vector, Target};
    assert!(capability_vector(true, Target::Unix).contains(&SSH_TUNNEL_CAPABILITY));
    assert!(!capability_vector(true, Target::Windows).contains(&SSH_TUNNEL_CAPABILITY));
    assert!(!capability_vector(false, Target::Unix).contains(&SSH_TUNNEL_CAPABILITY));

    let directory = tempdir().unwrap();
    let config = directory.path().join("config");
    let mut server =
        DaemonServer::new_with_paths(Some(config), Some(directory.path().join("auth")));
    // Opening the inventory is deferred: replacing its directory with a file
    // deterministically makes pairing unavailable, with no environment mutation.
    let blocked = directory.path().join("blocked");
    fs::write(&blocked, b"not a directory").unwrap();
    server.set_test_pairing_directory(blocked);
    let server = Arc::new(server);
    assert!(!server.paired_hosts().available().await);
    let local =
        tunnel_capability_exchange(Arc::clone(&server), false, tunnel_handshake_requests()).await;
    assert_tunnel_capabilities(&local, true);
    let paired = tunnel_capability_exchange(server, true, tunnel_handshake_requests()).await;
    assert_tunnel_capabilities(&paired, false);
}

#[tokio::test]
async fn ssh_login_grant_is_served_only_on_the_local_owner_socket() {
    let directory = tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(directory.path().join("config")),
        Some(directory.path().join("auth")),
    ));
    let mut requests = tunnel_handshake_requests();
    requests.push(DaemonRequest::RemoteIssueSshGrant {
        attach_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
    });
    let error_code = |responses: &[DaemonResponse]| match responses.last() {
        Some(DaemonResponse::Error { code, .. }) => code.clone(),
        other => panic!("expected a refusal, got {other:?}"),
    };
    let paired = tunnel_capability_exchange(Arc::clone(&server), true, requests.clone()).await;
    assert_eq!(error_code(&paired).as_deref(), Some("SSH_GRANT_LOCAL_ONLY"));
    // The owner socket reaches the grant itself. An `Off` gateway would start its loopback
    // listener for the grant, so a configured mode whose gateway is down is used: there is
    // nothing to forward to, and it is refused before any capability is written.
    server.remote_state().config.write().mode =
        crate::remote::state::RemoteNetworkMode::LocalNetwork;
    let local = tunnel_capability_exchange(Arc::clone(&server), false, requests).await;
    assert_eq!(error_code(&local).as_deref(), Some("REMOTE_GATEWAY_OFF"));
    assert!(!server
        .remote_state()
        .auth_manager
        .live_pairing_capability_accepts_attach_key(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        ));
}

#[tokio::test]
async fn ssh_tunnel_capability_absent_from_paired_reply() {
    let directory = tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(directory.path().join("config")),
        Some(directory.path().join("auth")),
    ));
    assert!(server.paired_hosts().available().await);
    let local =
        tunnel_capability_exchange(Arc::clone(&server), false, tunnel_handshake_requests()).await;
    assert_tunnel_capabilities(&local, true);
    let mut requests = tunnel_handshake_requests();
    requests.extend([
        DaemonRequest::SshTunnelStart {
            request: TunnelStartRequest {
                host_id: "host".into(),
                spec: None,
                spec_id: Some("saved".into()),
                host_revision: Some(0),
            },
        },
        DaemonRequest::SshTunnelStop {
            request: TunnelStopRequest {
                runtime_id: "runtime".into(),
            },
        },
        DaemonRequest::SshTunnelList,
        DaemonRequest::SshTunnelInvalidateHost {
            request: TunnelInvalidateHostRequest {
                host_id: "host".into(),
                host_revision: 1,
                identity: None,
            },
        },
        DaemonRequest::SshTunnelSpecsSave {
            request: TunnelSpecsSaveRequest {
                host_id: "host".into(),
                ..Default::default()
            },
        },
        DaemonRequest::SshTunnelSpecsReset,
        DaemonRequest::SshTunnelForgetHost {
            request: TunnelForgetHostRequest {
                host_id: "host".into(),
            },
        },
    ]);
    let responses = tunnel_capability_exchange(server, true, requests).await;
    assert_tunnel_capabilities(&responses[..2], false);
    assert_eq!(responses[2..].len(), 7);
    for response in &responses[2..] {
        let error = tunnel_response_error(response.clone());
        assert_eq!(error.code, IpcErrorCode::Unsupported);
        assert_eq!(error.details.as_ref().unwrap()["reason"], "local_only");
    }
}

#[test]
fn outcome_acknowledgement_errors_keep_the_daemon_code() {
    use crate::remote::backend::OutcomeAckError;
    assert!(acknowledge_outcome_response(DaemonResponse::AcknowledgeAgentOutcomeOk).is_ok());
    for (code, expected) in [
        (Some("SESSION_NOT_FOUND"), IpcErrorCode::SessionNotFound),
        (
            Some(OutcomeAckError::NoMirror.code()),
            IpcErrorCode::Unsupported,
        ),
        (
            Some(OutcomeAckError::Unsupported.code()),
            IpcErrorCode::Unsupported,
        ),
        (
            Some(OutcomeAckError::Uncertain(String::new()).code()),
            IpcErrorCode::Timeout,
        ),
        (
            Some(OutcomeAckError::Unreachable(String::new()).code()),
            IpcErrorCode::HostUnavailable,
        ),
        (
            Some(OutcomeAckError::Rejected(String::new()).code()),
            IpcErrorCode::InternalError,
        ),
        (None, IpcErrorCode::InternalError),
    ] {
        let error = acknowledge_outcome_response(DaemonResponse::Error {
            message: "refused".into(),
            code: code.map(str::to_owned),
            details: None,
        })
        .unwrap_err();
        assert_eq!(error.code, expected, "{code:?}");
        assert_eq!(error.message, "refused");
        assert_eq!(
            error.details.as_ref().map(|details| &details["code"]),
            code.map(|code| json!(code)).as_ref(),
            "{code:?}"
        );
    }
}

#[test]
fn a_goal_approval_outlasts_the_turn_start_wait_and_other_requests_keep_fifteen_seconds() {
    use crate::daemon::protocol::SupervisorGoalAction;
    let approve = DaemonRequest::SupervisorGoal {
        request: SupervisorGoalAction::Approve {
            lane_key: "ledger".into(),
        },
        supervisor_id: None,
    };
    assert_eq!(
        request_timeout(&approve),
        std::time::Duration::from_secs(180)
    );
    assert!(
        request_timeout(&approve)
            > std::time::Duration::from_millis(
                ferryx_agent_control_proto::delivery::TURN_START_MAX_MS
            )
    );
    let show = DaemonRequest::SupervisorGoal {
        request: SupervisorGoalAction::Show {
            lane_key: "ledger".into(),
        },
        supervisor_id: None,
    };
    assert_eq!(request_timeout(&show), std::time::Duration::from_secs(15));
    assert_eq!(
        request_timeout(&DaemonRequest::SupervisorSnapshot {
            supervisor_id: None
        }),
        std::time::Duration::from_secs(15)
    );
    assert_eq!(
        request_timeout(&DaemonRequest::Ping),
        std::time::Duration::from_secs(15)
    );
}

#[test]
fn a_supervisor_setup_run_outlasts_the_import_turn_and_status_keeps_fifteen_seconds() {
    use crate::daemon::protocol::SupervisorSetupAction;
    let run = DaemonRequest::SupervisorSetup {
        request: SupervisorSetupAction::Run {
            import_memory: true,
            projects: Vec::new(),
        },
        supervisor_id: None,
    };
    assert_eq!(request_timeout(&run), std::time::Duration::from_secs(180));
    // The import turn is a whole model turn; the old 15 s default cut it off mid-turn.
    assert!(request_timeout(&run) > std::time::Duration::from_secs(15));
    let projects_only = DaemonRequest::SupervisorSetup {
        request: SupervisorSetupAction::Run {
            import_memory: false,
            projects: Vec::new(),
        },
        supervisor_id: None,
    };
    assert_eq!(
        request_timeout(&projects_only),
        std::time::Duration::from_secs(180)
    );
    let status = DaemonRequest::SupervisorSetup {
        request: SupervisorSetupAction::Status,
        supervisor_id: None,
    };
    assert_eq!(request_timeout(&status), std::time::Duration::from_secs(15));
    let switches = DaemonRequest::SupervisorSetup {
        request: SupervisorSetupAction::ProjectMemory,
        supervisor_id: None,
    };
    assert_eq!(
        request_timeout(&switches),
        std::time::Duration::from_secs(15)
    );
}

#[test]
fn a_paired_stop_or_answer_gets_the_paired_mutation_budget_and_a_local_one_does_not() {
    use ferryx_agent_control_proto::AgentControlOp;
    let stop = |host_id: Option<&str>| DaemonRequest::AgentControl {
        request: AgentControlOp::Stop {
            session_id: "s".into(),
            request_id: None,
        },
        host_id: host_id.map(str::to_owned),
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    assert_eq!(
        request_timeout(&stop(Some("omarchy"))),
        DaemonClient::PAIRED_MUTATION_OUTER_TIMEOUT
    );
    assert_eq!(
        request_timeout(&stop(None)),
        std::time::Duration::from_secs(15)
    );
    let answer = DaemonRequest::AgentControl {
        request: AgentControlOp::Answer {
            session_id: "s".into(),
            prompt_id: "p".into(),
            screen_revision: "r".into(),
            answer: Default::default(),
            request_id: None,
        },
        host_id: Some("omarchy".into()),
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    assert_eq!(
        request_timeout(&answer),
        DaemonClient::PAIRED_MUTATION_OUTER_TIMEOUT
    );
}

#[test]
fn a_local_deliver_outlasts_the_ready_wait_the_submit_and_the_turn_start() {
    use crate::agent_control::{delivery, AgentControlOp};
    let deliver = |observe_ms: u64| DaemonRequest::AgentControl {
        request: AgentControlOp::Deliver {
            session_id: "s".into(),
            text: "notes".into(),
            request_id: "r".into(),
            observe_ms,
            expected_conversation_id: None,
        },
        host_id: None,
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    for observe_ms in [0, delivery::TURN_START_MAX_MS] {
        let request = deliver(observe_ms);
        let daemon_side = delivery::PANE_READY_WAIT
            + std::time::Duration::from_millis(
                crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS,
            )
            + delivery::observe_deadline(observe_ms);
        assert_eq!(
            request_timeout(&request),
            DaemonClient::outer_deadline_for_request(&request)
        );
        assert!(
            request_timeout(&request) > daemon_side,
            "observe_ms {observe_ms}"
        );
    }
}
use crate::daemon::server::DaemonServer;
use crate::remote::state::RemoteNetworkMode;
use std::os::unix::fs::symlink;
use tempfile::tempdir;
use tokio::net::UnixListener;
use tokio::sync::oneshot;

#[tokio::test]
async fn existing_only_reports_no_daemon_only_for_an_absent_or_refusing_socket() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let client = DaemonClient::existing_only_at(socket.clone(), Duration::ZERO);

    let absent = client.remote_get_status().await.unwrap_err();
    assert_eq!(absent.code, IpcErrorCode::HostUnavailable);
    assert_eq!(absent.message, EXISTING_ONLY_NO_DAEMON_MESSAGE);

    // A socket file nothing listens on: connection refused, still no daemon.
    crate::test_support::stale_unix_socket(&socket);
    assert_eq!(
        client.existing_only_absence().await.message,
        EXISTING_ONLY_NO_DAEMON_MESSAGE
    );

    // A live listener this client may not connect to belongs to an owner it cannot reach. File
    // modes deny nothing to root, so the refusal itself is judged here, whoever runs the test.
    let denied =
        DaemonClient::existing_only_connect_outcome(Some(std::io::ErrorKind::PermissionDenied));
    assert_eq!(denied.code, IpcErrorCode::DaemonAccessDenied);
    assert_eq!(denied.message, EXISTING_ONLY_ACCESS_DENIED_MESSAGE);
    // Under a user the mode does deny, the real socket says the same.
    std::fs::remove_file(&socket).unwrap();
    let _listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o000)).unwrap();
    let refused = std::os::unix::net::UnixStream::connect(&socket)
        .err()
        .map(|error| error.kind());
    assert_eq!(
        client.existing_only_absence().await,
        DaemonClient::existing_only_connect_outcome(refused)
    );
}

/// `remote ssh-grant` on a target whose daemon is down must get the code it exits with
/// `SSH_GRANT_EXIT_NO_DAEMON` on; any other unreachable socket must not.
#[tokio::test]
async fn ssh_grant_names_an_absent_daemon_so_the_router_starts_it() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let error = DaemonClient::existing_only_at(socket.clone(), Duration::ZERO)
        .remote_issue_ssh_grant("key".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, DAEMON_NOT_RUNNING);

    let error = DaemonClient::new_with_socket(socket)
        .remote_issue_ssh_grant("key".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, "PAIRED_HOST_UNAVAILABLE");
}

#[tokio::test]
async fn remote_input_socket_sessions_do_not_block_each_other() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("isolated-input.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut entered = Some(entered_tx);
        let mut release = Some(release_rx);
        let mut peers = tokio::task::JoinSet::new();
        for index in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let entered = if index == 0 { entered.take() } else { None };
            let release = if index == 0 { release.take() } else { None };
            peers.spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let handshake = DaemonResponse::HandshakeOk {
                    version: DAEMON_PROTOCOL_VERSION,
                    pid: std::process::id(),
                    epoch: 1,
                    binary_path: None,
                    binary_mtime_ms: None,
                    daemon_version: None,
                    // Legacy mock daemon does not advertise split admission.
                    capabilities: Vec::new(),
                    admission_time_unix_ms: None,
                };
                write
                    .write_all(
                        format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes(),
                    )
                    .await
                    .unwrap();
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                let request: DaemonRequest = serde_json::from_str(&line).unwrap();
                assert!(matches!(request, DaemonRequest::RemoteWrite { .. }));
                if let Some(entered) = entered {
                    entered.send(()).unwrap();
                }
                if let Some(release) = release {
                    release.await.unwrap();
                }
                write.write_all(b"{\"type\":\"pong\"}\n").await.unwrap();
            });
        }
        while let Some(peer) = peers.join_next().await {
            peer.unwrap();
        }
    });
    let client = DaemonClient::new_with_socket(socket);
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .send_interactive_request(DaemonRequest::RemoteWrite {
                session_id: "first".into(),
                generation: 1,
                data: b"a".to_vec(),
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(
        Duration::from_secs(2),
        client.send_interactive_request(DaemonRequest::RemoteWrite {
            session_id: "second".into(),
            generation: 1,
            data: b"b".to_vec(),
        }),
    )
    .await;
    release_tx.send(()).unwrap();
    assert!(matches!(second.unwrap().unwrap(), DaemonResponse::Pong));
    assert!(matches!(
        first.await.unwrap().unwrap(),
        DaemonResponse::Pong
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn local_input_socket_sessions_do_not_block_each_other() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("isolated-local-input.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut entered = Some(entered_tx);
        let mut release = Some(release_rx);
        let mut peers = tokio::task::JoinSet::new();
        for index in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let entered = if index == 0 { entered.take() } else { None };
            let release = if index == 0 { release.take() } else { None };
            peers.spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let handshake = DaemonResponse::HandshakeOk {
                    version: DAEMON_PROTOCOL_VERSION,
                    pid: std::process::id(),
                    epoch: 1,
                    binary_path: None,
                    binary_mtime_ms: None,
                    daemon_version: None,
                    // Legacy mock daemon does not advertise split admission.
                    capabilities: Vec::new(),
                    admission_time_unix_ms: None,
                };
                write
                    .write_all(
                        format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes(),
                    )
                    .await
                    .unwrap();
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                let request: DaemonRequest = serde_json::from_str(&line).unwrap();
                if let Some(entered) = entered {
                    assert!(matches!(request, DaemonRequest::Write { .. }));
                    entered.send(()).unwrap();
                }
                if let Some(release) = release {
                    release.await.unwrap();
                    write.write_all(b"{\"type\":\"writeOk\"}\n").await.unwrap();
                } else {
                    // Session B arrives while session A is stalled
                    assert!(matches!(request, DaemonRequest::Write { .. }));
                    write.write_all(b"{\"type\":\"writeOk\"}\n").await.unwrap();
                }
            });
        }
        while let Some(peer) = peers.join_next().await {
            peer.unwrap();
        }
    });
    let client = DaemonClient::new_with_socket(socket);
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .send_interactive_request(DaemonRequest::Write {
                session_id: "local-first".into(),
                data: b"hello".to_vec(),
                expected_conversation_id: None,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .unwrap()
        .unwrap();
    // Session A is stalled in server waiting for release_rx.
    // Session B sends Write on its own per-session slot and must complete without blocking.
    let second = tokio::time::timeout(
        Duration::from_secs(2),
        client.send_interactive_request(DaemonRequest::Write {
            session_id: "local-second".into(),
            data: b"world".to_vec(),
            expected_conversation_id: None,
        }),
    )
    .await;
    release_tx.send(()).unwrap();
    assert!(matches!(second.unwrap().unwrap(), DaemonResponse::WriteOk));
    assert!(matches!(
        first.await.unwrap().unwrap(),
        DaemonResponse::WriteOk
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn local_resize_session_does_not_block_on_stalled_write_session() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("isolated-local-resize.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut entered = Some(entered_tx);
        let mut release = Some(release_rx);
        let mut peers = tokio::task::JoinSet::new();
        for index in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let entered = if index == 0 { entered.take() } else { None };
            let release = if index == 0 { release.take() } else { None };
            peers.spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let handshake = DaemonResponse::HandshakeOk {
                    version: DAEMON_PROTOCOL_VERSION,
                    pid: std::process::id(),
                    epoch: 1,
                    binary_path: None,
                    binary_mtime_ms: None,
                    daemon_version: None,
                    // Legacy mock daemon does not advertise split admission.
                    capabilities: Vec::new(),
                    admission_time_unix_ms: None,
                };
                write
                    .write_all(
                        format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes(),
                    )
                    .await
                    .unwrap();
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                let request: DaemonRequest = serde_json::from_str(&line).unwrap();
                if let Some(entered) = entered {
                    assert!(matches!(request, DaemonRequest::Write { .. }));
                    entered.send(()).unwrap();
                }
                if let Some(release) = release {
                    release.await.unwrap();
                    write.write_all(b"{\"type\":\"writeOk\"}\n").await.unwrap();
                } else {
                    // Session B arrives with Resize while session A is stalled on Write
                    assert!(matches!(request, DaemonRequest::Resize { .. }));
                    write.write_all(b"{\"type\":\"resizeOk\"}\n").await.unwrap();
                }
            });
        }
        while let Some(peer) = peers.join_next().await {
            peer.unwrap();
        }
    });
    let client = DaemonClient::new_with_socket(socket);
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .send_interactive_request(DaemonRequest::Write {
                session_id: "local-first".into(),
                data: b"hello".to_vec(),
                expected_conversation_id: None,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .unwrap()
        .unwrap();
    // Session A is stalled. Session B sends Resize and must succeed immediately.
    let second = tokio::time::timeout(
        Duration::from_secs(2),
        client.send_interactive_request(DaemonRequest::Resize {
            session_id: "local-second".into(),
            cols: 80,
            rows: 24,
        }),
    )
    .await;
    release_tx.send(()).unwrap();
    assert!(matches!(second.unwrap().unwrap(), DaemonResponse::ResizeOk));
    assert!(matches!(
        first.await.unwrap().unwrap(),
        DaemonResponse::WriteOk
    ));
    server.await.unwrap();
}

#[test]
fn test_p09_outer_budget_covers_all_underlying_phase_budgets() {
    // Mutation performs: capabilities (45) + journal (45) + mutation (60) = 150s minimum before margin
    let mutation_phases_sum = DaemonClient::PAIRED_CAPABILITIES_BUDGET_SECS
        + DaemonClient::PAIRED_JOURNAL_BUDGET_SECS
        + DaemonClient::PAIRED_MUTATION_BUDGET_SECS;
    assert!(
        DaemonClient::PAIRED_MUTATION_OUTER_TIMEOUT.as_secs() >= mutation_phases_sum,
        "Mutation outer timeout ({}s) must be >= phase sum ({}s)",
        DaemonClient::PAIRED_MUTATION_OUTER_TIMEOUT.as_secs(),
        mutation_phases_sum
    );

    // Query performs: capabilities (45) + journal (45) + query (45) = 135s minimum before margin
    let query_phases_sum = DaemonClient::PAIRED_CAPABILITIES_BUDGET_SECS
        + DaemonClient::PAIRED_JOURNAL_BUDGET_SECS
        + DaemonClient::PAIRED_QUERY_BUDGET_SECS;
    assert!(
        DaemonClient::PAIRED_QUERY_OUTER_TIMEOUT.as_secs() >= query_phases_sum,
        "Query outer timeout ({}s) must be >= phase sum ({}s)",
        DaemonClient::PAIRED_QUERY_OUTER_TIMEOUT.as_secs(),
        query_phases_sum
    );

    // Reattach performs: capabilities (45) + session query (45) + ticket (45) = 135s minimum before margin
    let reattach_phases_sum = DaemonClient::PAIRED_CAPABILITIES_BUDGET_SECS
        + DaemonClient::PAIRED_QUERY_BUDGET_SECS
        + DaemonClient::PAIRED_TICKET_BUDGET_SECS;
    let reattach_req = DaemonRequest::PairedTerminalReattach {
        descriptor: crate::terminal::paired_daemon::Descriptor {
            host_id: "host-1".into(),
            generation: crate::scoped_contracts::Epoch(1),
            target: crate::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "m-1".into(),
                daemon_epoch: crate::scoped_contracts::Epoch(1),
                session_id: "s-1".into(),
            },
            after_sequence: None,
        },
        workspace_id: None,
    };
    let reattach_timeout = DaemonClient::outer_deadline_for_request(&reattach_req);
    assert!(
        reattach_timeout.as_secs() >= reattach_phases_sum,
        "Reattach outer timeout ({}s) must be >= phase sum ({}s)",
        reattach_timeout.as_secs(),
        reattach_phases_sum
    );
}

#[test]
fn p08_upgrade_rpc_inherits_admission() {
    let client = DaemonClient::new_with_socket(PathBuf::from("unused-p08.sock"));
    client.upgrade_requested.store(true, Ordering::SeqCst);
    let rpc = client.upgrade_rpc_client();
    assert!(
        Arc::ptr_eq(&client.upgrade_requested, &rpc.upgrade_requested),
        "internal upgrade RPC must share admission with its originating client"
    );
    assert!(
        rpc.upgrade_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err(),
        "an internal stale handshake must not admit another upgrade"
    );
}

#[tokio::test]
async fn test_p09_paired_host_request_timeout_budget_and_ambiguity() {
    tokio::time::pause();

    let dir = tempdir().unwrap();
    let socket = dir.path().join("p09.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let reply = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 1,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        write
            .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let caps_reply = DaemonResponse::CapabilitiesOk {
            capabilities: vec!["pairedHostInventoryV1".into()],
        };
        write
            .write_all(format!("{}\n", serde_json::to_string(&caps_reply).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        tokio::time::sleep(Duration::from_secs(300)).await;
    });

    let client = DaemonClient::new_with_socket(socket);
    let req_id = "p09-test-request-id".to_string();
    let op_req = crate::paired_host::client::OperationRequest {
        host_id: "host-1".into(),
        generation: crate::scoped_contracts::Epoch(1),
        operation: crate::paired_host::client::Operation::CreateSession {
            request: crate::remote::machine_protocol::CreateSessionRequest {
                request_id: req_id.clone(),
                workspace_id: "ws-1".into(),
                worktree: None,
                worktree_path: None,
                cols: 80,
                rows: 24,
                inherit_from_session_id: None,
                cwd_relative: None,
                startup: crate::remote::machine_protocol::Startup::Shell,
                shell: None,
                opener: None,
            },
        },
    };

    let op_task = tokio::spawn(async move { client.paired_host_operation(op_req).await });

    // Give the task a moment to connect and do handshake before advancing time
    tokio::task::yield_now().await;

    // Advance time by 36 seconds:
    // Pre-fix: 35s flat timeout has already fired and failed with PAIRED_HOST_UNAVAILABLE.
    // Post-fix: Outer deadline exceeds 120s (inner 60 + 45 + margin), so it is STILL pending at 36s.
    tokio::time::advance(Duration::from_secs(36)).await;
    tokio::task::yield_now().await;

    assert!(!op_task.is_finished(), "Mutation timed out prematurely at <= 36s; outer deadline must exceed inner budget (> 120s)");

    tokio::time::advance(Duration::from_secs(150)).await;
    let err = op_task.await.unwrap().unwrap_err();

    assert_eq!(
        err.code, "TIMEOUT",
        "Expected TIMEOUT error code on deadline expiry, got {}",
        err.code
    );
    assert!(
        err.ambiguous,
        "Ambiguous must be true when mutation transport deadline expires"
    );
    assert_eq!(err.request_id, Some(req_id));

    server.abort();
}

#[tokio::test]
async fn ssh_reconnect_safety_desktop_missing_generation_never_uses_legacy_write() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("desktop.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let reply = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 1,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        write
            .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let request: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
        let reply = DaemonResponse::RemoteSessionError {
            failure: crate::terminal::remote::RemoteFailure::new(
                crate::terminal::remote::RemoteFailureKind::Disconnected,
                "offline",
            ),
        };
        write
            .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
            .await
            .unwrap();
        request
    });
    let client = DaemonClient::new_with_socket(socket);
    client
        .write_terminal("remote", b"never replay".to_vec())
        .await
        .expect_err("fail closed");
    let request = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(request, DaemonRequest::RemoteSessionDetails { .. }),
        "must classify before legacy dispatch: {request:?}"
    );
}

#[tokio::test]
async fn ssh_reconnect_safety_desktop_remote_control_is_not_queued() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("control-busy.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (ping_seen_tx, ping_seen_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let handshake = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 1,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        // Connection 1 (desktop control): answer the handshake, receive the Ping,
        // and hold the reply so the control slot stays busy for the whole test.
        // Its handling is parked on a subtask so the session connection below can
        // still be accepted while the control reply is withheld.
        let (control, _) = listener.accept().await.unwrap();
        let (read, mut write) = control.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        write
            .write_all(format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Ping
        ));
        let ping_seen_tx = ping_seen_tx;
        let release_rx = release_rx;
        let control_task = tokio::spawn(async move {
            ping_seen_tx.send(()).unwrap();
            release_rx.await.unwrap();
            write.write_all(b"{\"type\":\"pong\"}\n").await.unwrap();
        });
        // Connection 2 (session slot): the remote input must arrive here while the
        // control connection is still pending.
        let (session, _) = listener.accept().await.unwrap();
        let (read, mut write) = session.into_split();
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        write
            .write_all(format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::RemoteWrite { .. }
        ));
        write.write_all(b"{\"type\":\"writeOk\"}\n").await.unwrap();
        control_task.await.unwrap();
    });
    let client = DaemonClient::new_with_socket(socket);
    let control = {
        let client = client.clone();
        tokio::spawn(async move { client.send_request(DaemonRequest::Ping).await })
    };
    tokio::time::timeout(Duration::from_secs(2), ping_seen_rx)
        .await
        .expect("control connection must deliver the Ping")
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        client.write_terminal_at_generation("remote", Some(7), b"key".to_vec()),
    )
    .await
    .expect("remote input must not wait behind a busy desktop control connection")
    .expect("remote input must complete on its own session slot");
    assert!(
        !control.is_finished(),
        "held control request must still be pending while remote input completes"
    );
    release_tx.send(()).unwrap();
    control.await.unwrap().unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn test_daemon_readiness_requires_exact_stdout_token_without_polling() {
    let (mut writer, reader) = tokio::io::duplex(256);
    let wait = tokio::spawn(async move {
        wait_for_daemon_ready(BufReader::new(reader), Duration::from_secs(1)).await
    });

    writer
        .write_all(b"booting\nFERRYX_DAEMON_READY_EXTRA\n")
        .await
        .unwrap();
    tokio::task::yield_now().await;
    assert!(!wait.is_finished(), "near-match must not signal readiness");
    writer.write_all(b"FERRYX_DAEMON_READY\n").await.unwrap();
    wait.await.unwrap().expect("exact token signals readiness");
}

#[test]
fn test_daemon_ready_budget_covers_first_launch_signature_validation() {
    // The first launch of a freshly installed (re-signed or re-notarized) bundle pays
    // Gatekeeper/XProtect validation before the daemon can emit its readiness token.
    // A budget under that cost makes spawn_daemon_process kill the daemon it just
    // spawned, which surfaces as "daemon startup timed out waiting for readiness signal"
    // and leaves a stale socket behind.
    assert!(
            DAEMON_READY_TIMEOUT >= Duration::from_secs(20),
            "readiness budget {DAEMON_READY_TIMEOUT:?} is too tight for first-launch signature validation"
        );
}

#[tokio::test]
async fn test_daemon_readiness_fails_immediately_when_daemon_process_dies() {
    // A wider budget must not slow down genuine failures: a daemon that exits without
    // emitting the token closes stdout, and that EOF has to fail right away instead of
    // burning the whole readiness budget.
    let (writer, reader) = tokio::io::duplex(256);
    drop(writer);

    let started = std::time::Instant::now();
    let error = wait_for_daemon_ready(BufReader::new(reader), DAEMON_READY_TIMEOUT)
        .await
        .expect_err("closed stdout must not be reported as readiness");

    assert!(
        error.message.contains("stdout closed"),
        "unexpected error: {}",
        error.message
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "EOF must fail fast, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn test_client_handshake_read_times_out() {
    // The endpoint vanished after accepting: the owner is Absent, so the timeout stays an
    // I/O error rather than a busy owner.
    let dir = tempdir().unwrap();
    let (error, _) = silent_handshake_outcome(dir.path(), true).await;
    assert_eq!(error.code, IpcErrorCode::IoError);
    assert_eq!(error.message, "Handshake timed out");
}

/// Runs one Ping against an endpoint that accepts and reads the handshake but never answers,
/// and returns the client's error plus the files the client left beside the endpoint.
/// `unlink_after_accept` removes the socket once the handshake arrived (an Absent owner).
async fn silent_handshake_outcome(
    dir: &Path,
    unlink_after_accept: bool,
) -> (IpcError, Vec<String>) {
    let socket_path = dir.join("daemon.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let (handshake_seen_tx, handshake_seen_rx) = oneshot::channel();
    let (release_server_tx, release_server_rx) = oneshot::channel::<()>();

    let unlink_path = socket_path.clone();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, _write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Handshake { .. }
        ));
        if unlink_after_accept {
            drop(listener);
            std::fs::remove_file(&unlink_path).unwrap();
        }
        let _ = handshake_seen_tx.send(());
        // Held open, silently, until the test has the client's outcome.
        let _ = release_server_rx.await;
    });

    let client = DaemonClient::new_with_socket(socket_path);
    let request_task = tokio::spawn(async move { client.send_request(DaemonRequest::Ping).await });

    tokio::time::timeout(Duration::from_secs(1), handshake_seen_rx)
        .await
        .expect("server must receive the handshake")
        .expect("server must signal handshake receipt");

    // Five-second handshake wait plus one bounded owner classification.
    let result = tokio::time::timeout(Duration::from_secs(10), request_task)
        .await
        .expect("client must stop waiting after the five-second handshake timeout")
        .expect("client request task must not panic");
    let error = result.expect_err("silent daemon must fail the handshake");

    let _ = release_server_tx.send(());
    server_task.await.unwrap();
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    (error, files)
}

/// Todo 2 (a): an accepted connection that answers no handshake while its owner cannot be
/// identified is DAEMON_BUSY, and the client starts nothing - no admission lock, no
/// pending-start marker. The owner is Unknown through row 5: the lock is free and the
/// endpoint silent, but owner.json names a live process (this test process, real start time).
#[tokio::test]
async fn a_silent_handshake_with_an_unknown_owner_is_daemon_busy_and_starts_nothing() {
    let dir = tempdir().unwrap();
    let pid = std::process::id();
    let start_time = owner_admission::process_start_time(pid).expect("own start time");
    owner_admission::write_record_atomic(
        &dir.path().join(owner_admission::OWNER_FILE),
        &owner_admission::OwnerRecord {
            pid,
            start_time,
            generation_key: "gen-test".to_string(),
            epoch: 1,
            supervisor_pid: None,
            supervisor_start_time: None,
            audit_session_id: None,
            continuity: false,
        },
    )
    .unwrap();
    let (error, files) = silent_handshake_outcome(dir.path(), false).await;
    assert_eq!(error.code, IpcErrorCode::DaemonBusy, "{}", error.message);
    let details = error.details.expect("busy details");
    assert_eq!(details["type"], "daemonOwnerBusy");
    assert_eq!(details["cause"], "handshakeSilent");
    assert!(
        details["ownerState"]
            .as_str()
            .unwrap()
            .starts_with("Unknown"),
        "{details}"
    );
    assert_eq!(
        files,
        vec![
            "daemon.sock".to_string(),
            owner_admission::OWNER_FILE.to_string()
        ],
        "the client must create no admission or start file"
    );
}

/// Todo 2 row 4 (amended): a free daemon lock with a silent endpoint is a stale listener, not
/// an owner - a live daemon takes the lock before it binds (server.rs acquire_daemon_locks
/// precedes the bind), so it is caught by rows 2-3. The client reports the plain handshake
/// timeout, never DAEMON_BUSY, destroys nothing (the endpoint stays, no record is written),
/// and admission then lets exactly one start through while the stale listener is still there.
#[tokio::test]
async fn a_silent_handshake_behind_a_free_lock_is_not_busy_and_admits_one_start() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("daemon.sock");
    // Bound and never accepted: connect and the handshake write succeed, no frame ever comes.
    let _stale = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    let client = DaemonClient::new_with_socket(socket_path.clone());
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        client.send_request(DaemonRequest::Ping),
    )
    .await
    .expect("client must stop waiting after the five-second handshake timeout")
    .expect_err("a silent endpoint must fail the handshake");
    assert_ne!(error.code, IpcErrorCode::DaemonBusy, "{}", error.message);
    assert_eq!(error.code, IpcErrorCode::IoError);
    assert_eq!(error.message, "Handshake timed out");
    let listed = |dir: &Path| {
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        files
    };
    assert_eq!(
        listed(dir.path()),
        vec!["daemon.sock".to_string()],
        "the client destroys and writes nothing"
    );

    let paths = owner_admission::AdmissionPaths::for_endpoint(&socket_path);
    let admitted = owner_admission::admit(
        &paths,
        &owner_admission::RuntimeProbe { paths: &paths },
        "gen-test",
        Duration::ZERO,
    )
    .unwrap();
    assert!(
        matches!(admitted, owner_admission::Admit::Start(_)),
        "the stale listener must not block a start"
    );
    let files = listed(dir.path());
    assert!(
        files.contains(&"daemon.sock".to_string()),
        "admission removes nothing: {files:?}"
    );
    assert!(
        files.contains(&owner_admission::STARTING_FILE.to_string()),
        "exactly one pending start: {files:?}"
    );
    assert!(
        !files.contains(&owner_admission::OWNER_FILE.to_string()),
        "{files:?}"
    );
}

/// Todo 2 (a) with a live owner: the daemon lock is held and owner.json names a live process
/// (this test process, with its real start time), so the silent owner is Alive and busy.
#[tokio::test]
async fn a_silent_handshake_with_an_alive_owner_is_daemon_busy() {
    let dir = tempdir().unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.path().join("daemon.lock"))
        .unwrap();
    let _held =
        crate::daemon::instance_lock::DaemonLockFile::try_lock(lock).expect("take the daemon lock");
    let pid = std::process::id();
    let start_time = owner_admission::process_start_time(pid).expect("own start time");
    owner_admission::write_record_atomic(
        &dir.path().join(owner_admission::OWNER_FILE),
        &owner_admission::OwnerRecord {
            pid,
            start_time,
            generation_key: "gen-test".to_string(),
            epoch: 1,
            supervisor_pid: None,
            supervisor_start_time: None,
            audit_session_id: None,
            continuity: false,
        },
    )
    .unwrap();

    let (error, files) = silent_handshake_outcome(dir.path(), false).await;
    assert_eq!(error.code, IpcErrorCode::DaemonBusy, "{}", error.message);
    let details = error.details.expect("busy details");
    assert_eq!(details["cause"], "handshakeSilent");
    assert_eq!(
        details["ownerState"],
        format!(
            "{:?}",
            owner_admission::OwnerState::Alive { pid, start_time }
        )
    );
    assert_eq!(
        files,
        vec![
            "daemon.lock".to_string(),
            "daemon.sock".to_string(),
            owner_admission::OWNER_FILE.to_string()
        ],
        "the client must create no admission or start file"
    );
}

/// The QA receipt carries the typed outcome, correlated to the armed listener stall.
#[cfg(feature = "local-split-qa")]
#[test]
fn a_daemon_busy_outcome_is_recorded_as_a_qa_receipt_for_the_armed_stall() {
    use ferryx_foundation::qa_barrier::{QaBarrierChannel, LISTENER_STALL_BARRIER};
    let root = tempdir().unwrap();
    std::fs::write(
        root.path()
            .join(format!("{LISTENER_STALL_BARRIER}.arm.json")),
        json!({ "name": LISTENER_STALL_BARRIER, "runId": "run-q04", "operationId": "q04-run-q04" })
            .to_string(),
    )
    .unwrap();
    let channel = QaBarrierChannel::new(root.path().to_path_buf(), "run-q04".to_string());
    let mut receipts = channel.subscribe_receipts();
    let busy = daemon_busy(
        "busy".to_string(),
        "handshakeSilent",
        &owner_admission::OwnerState::Unknown {
            reason: "silent".to_string(),
        },
    );

    record_daemon_busy(&channel, &busy);

    let event = receipts
        .try_recv()
        .expect("the receipt event is published once the line is written");
    assert_eq!(event.name, DAEMON_CLIENT_BUSY_RECEIPT);
    assert_eq!(event.payload["code"], "DAEMON_BUSY");
    assert_eq!(event.payload["runId"], "run-q04");
    assert_eq!(event.payload["operationId"], "q04-run-q04");
    assert_eq!(event.payload["details"]["cause"], "handshakeSilent");
    let text = std::fs::read_to_string(
        root.path()
            .join(format!("{DAEMON_CLIENT_BUSY_RECEIPT}.receipt.jsonl")),
    )
    .unwrap();
    let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(line, event.payload);
}

fn init_test_git_repo() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(dir.path())
        .output();
    dir
}

#[tokio::test]
async fn test_client_reuses_persistent_connection_without_rehandshaking() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_reuse.sock");

    let listener = UnixListener::bind(&socket_path).unwrap();
    let (tx_done, rx_done) = oneshot::channel();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        // 1. Handshake
        reader.read_line(&mut line).await.unwrap();
        let hs: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(hs, DaemonRequest::Handshake { .. }));
        let hs_resp = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 999,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        let mut hs_json = serde_json::to_string(&hs_resp).unwrap();
        hs_json.push('\n');
        write_half.write_all(hs_json.as_bytes()).await.unwrap();

        // 2. First request: ListSessions
        line.clear();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "Expected first request on persistent connection");
        let req1: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(req1, DaemonRequest::ListSessions));
        let resp1 = DaemonResponse::ListSessionsOk {
            epoch: 999,
            sessions: vec!["session-1".to_string()],
        };
        let mut resp1_json = serde_json::to_string(&resp1).unwrap();
        resp1_json.push('\n');
        write_half.write_all(resp1_json.as_bytes()).await.unwrap();

        // 3. Second request: Ping (MUST be on same stream without handshake)
        line.clear();
        let n2 = reader.read_line(&mut line).await.unwrap();
        assert!(
            n2 > 0,
            "Expected second request on same persistent connection without disconnect"
        );
        let req2: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
        assert!(
            matches!(req2, DaemonRequest::Ping),
            "Expected Ping request on persistent stream, got {line}"
        );
        let resp2 = DaemonResponse::Pong;
        let mut resp2_json = serde_json::to_string(&resp2).unwrap();
        resp2_json.push('\n');
        write_half.write_all(resp2_json.as_bytes()).await.unwrap();

        let _ = tx_done.send(true);
    });

    let client = DaemonClient::new_with_socket(socket_path);
    let res1 = client
        .send_request(DaemonRequest::ListSessions)
        .await
        .unwrap();
    assert!(matches!(res1, DaemonResponse::ListSessionsOk { .. }));

    let res2 = client.send_request(DaemonRequest::Ping).await.unwrap();
    assert!(matches!(res2, DaemonResponse::Pong));

    server_task.await.unwrap();
    assert!(rx_done.await.unwrap());
}

#[tokio::test]
async fn test_client_reconnects_transparently_when_socket_dropped() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_reconnect.sock");

    let listener = UnixListener::bind(&socket_path).unwrap();
    let (tx_done, rx_done) = oneshot::channel();

    let server_task = tokio::spawn(async move {
        // --- Connection 1 ---
        let (stream1, _) = listener.accept().await.unwrap();
        let (read1, mut write1) = stream1.into_split();
        let mut reader1 = BufReader::new(read1);
        let mut line = String::new();

        // Handshake 1
        reader1.read_line(&mut line).await.unwrap();
        let hs_resp = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 999,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        let mut hs_json = serde_json::to_string(&hs_resp).unwrap();
        hs_json.push('\n');
        write1.write_all(hs_json.as_bytes()).await.unwrap();

        // Request 1: ListSessions
        line.clear();
        reader1.read_line(&mut line).await.unwrap();
        let resp1 = DaemonResponse::ListSessionsOk {
            epoch: 999,
            sessions: vec!["s1".to_string()],
        };
        let mut resp1_json = serde_json::to_string(&resp1).unwrap();
        resp1_json.push('\n');
        write1.write_all(resp1_json.as_bytes()).await.unwrap();

        // Drop connection 1 explicitly
        drop(write1);
        drop(reader1);

        // --- Connection 2 (transparent reconnect)
        let (stream2, _) = listener.accept().await.unwrap();
        let (read2, mut write2) = stream2.into_split();
        let mut reader2 = BufReader::new(read2);

        // Handshake 2 on new connection
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        let hs2: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(hs2, DaemonRequest::Handshake { .. }));
        write2.write_all(hs_json.as_bytes()).await.unwrap();

        // Request 2 on new connection: Ping
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        let req2: DaemonRequest = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(req2, DaemonRequest::Ping));
        let resp2 = DaemonResponse::Pong;
        let mut resp2_json = serde_json::to_string(&resp2).unwrap();
        resp2_json.push('\n');
        write2.write_all(resp2_json.as_bytes()).await.unwrap();

        let _ = tx_done.send(true);
    });

    let client = DaemonClient::new_with_socket(socket_path);
    let res1 = client
        .send_request(DaemonRequest::ListSessions)
        .await
        .unwrap();
    assert!(matches!(res1, DaemonResponse::ListSessionsOk { .. }));

    let res2 = client.send_request(DaemonRequest::Ping).await.unwrap();
    assert!(matches!(res2, DaemonResponse::Pong));

    server_task.await.unwrap();
    assert!(rx_done.await.unwrap());
}

#[tokio::test]
async fn test_client_dedicated_attach_stream_does_not_monopolize_control_connection() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_dedicated.sock");

    let listener = UnixListener::bind(&socket_path).unwrap();
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = Arc::clone(&server_clone);
            tokio::spawn(async move {
                s.handle_client(stream).await;
            });
        }
    });

    let client = DaemonClient::new_with_socket(socket_path.clone());

    // 1. Spawn a terminal session
    let session_id = client
        .spawn_terminal(
            "test-req-1".to_string(),
            "default".to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
        )
        .await
        .expect("spawn terminal");

    // 2. Attach dedicated stream
    let mut attachment = client
        .attach(&session_id, None)
        .await
        .expect("attach dedicated stream");

    assert_eq!(attachment.session_id, session_id);
    assert!(attachment.epoch > 0);

    // 3. Send control requests on persistent connection WHILE attachment stream is alive
    client.ping().await.expect("ping on control connection");
    client
        .write_terminal(&session_id, b"echo v2_test\n".to_vec())
        .await
        .expect("write on control connection");
    client
        .resize_terminal(&session_id, 100, 30)
        .await
        .expect("resize on control connection");

    let desc = client
        .describe_session(&session_id)
        .await
        .expect("describe on control connection");
    assert_eq!(desc.cols, 100);
    assert_eq!(desc.rows, 30);

    let sessions = client
        .list_sessions()
        .await
        .expect("list on control connection");
    assert!(sessions.contains(&session_id));

    // 4. Verify attachment receives streamed output
    let msg = tokio::time::timeout(Duration::from_secs(2), attachment.messages.recv())
        .await
        .expect("timed out waiting for output")
        .expect("received stream message");

    match msg {
        DaemonStreamMessage::Output {
            session_id: s_id,
            sequence,
            data,
            ..
        } => {
            assert_eq!(s_id, session_id);
            assert!(sequence >= 1);
            assert!(!data.is_empty());
        }
        other => panic!("Expected Output message, got {other:?}"),
    }

    client
        .close_terminal(&session_id)
        .await
        .expect("close terminal");

    server_task.abort();
}

#[tokio::test]
async fn test_client_spawn_describe_attach_write_cycle() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_cycle.sock");

    let listener = UnixListener::bind(&socket_path).unwrap();
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = Arc::clone(&server_clone);
            tokio::spawn(async move {
                s.handle_client(stream).await;
            });
        }
    });

    let client = DaemonClient::new_with_socket(socket_path);

    let session_id = client
        .spawn_terminal(
            "cycle-req-1".to_string(),
            "default".to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 90,
                rows: 35,
                shell: None,
            },
        )
        .await
        .expect("spawn terminal");

    let session_id_2 = client
        .spawn_terminal(
            "cycle-req-1".to_string(),
            "default".to_string(),
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 90,
                rows: 35,
                shell: None,
            },
        )
        .await
        .expect("idempotent spawn");
    assert_eq!(session_id, session_id_2);

    let details = client
        .describe_session(&session_id)
        .await
        .expect("describe session");
    assert_eq!(details.session_id, session_id);
    assert_eq!(details.cols, 90);
    assert_eq!(details.rows, 35);
    assert!(details.running);

    client
        .signal_terminal(&session_id, TerminalSignal::Interrupt)
        .await
        .expect("signal terminal");

    client
        .close_terminal(&session_id)
        .await
        .expect("close terminal");

    let sessions = client.list_sessions().await.expect("list sessions");
    assert!(!sessions.contains(&session_id));

    server_task.abort();
}

#[tokio::test]
async fn test_client_workspace_registration_and_remote_apis() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_workspace_remote.sock");

    let listener = UnixListener::bind(&socket_path).unwrap();
    let server = Arc::new(DaemonServer::new());
    // Stay off the workstation's relay connection.
    server.remote_state().config.write().mode = RemoteNetworkMode::LocalNetwork;
    let server_clone = Arc::clone(&server);

    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = Arc::clone(&server_clone);
            tokio::spawn(async move {
                s.handle_client(stream).await;
            });
        }
    });

    let client = DaemonClient::new_with_socket(socket_path);

    // 1. Workspace registration
    let repo = init_test_git_repo();
    client
        .register_workspace("ws-project", repo.path().to_str().unwrap())
        .await
        .expect("register workspace");

    // 2. Remote control typed APIs
    let status = client.remote_get_status().await.expect("remote get status");
    assert_eq!(status.mode, RemoteNetworkMode::LocalNetwork);
    assert!(!status.is_running);

    let devices = client.remote_list_devices().await.expect("list devices");
    assert!(devices.is_empty());

    let sel = RemoteActiveDesktopSelection {
        workspace_id: Some("ws-project".to_string()),
        worktree_slug: None,
        worktree_label: None,
        session_id: None,
        ..Default::default()
    };
    client
        .remote_set_active_selection(Some(sel.clone()))
        .await
        .expect("set active selection");

    let fetched_sel = client
        .remote_get_active_selection()
        .await
        .expect("get active selection");
    assert_eq!(fetched_sel, Some(sel));

    server_task.abort();
}

#[tokio::test]
async fn test_mutating_request_is_not_retried_after_ambiguous_delivery() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_ambiguous_write.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let server_task = tokio::spawn(async move {
        let (stream1, _) = listener.accept().await.unwrap();
        let (read1, mut write1) = stream1.into_split();
        let mut reader1 = BufReader::new(read1);
        let mut line = String::new();

        reader1.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Handshake { .. }
        ));
        let handshake = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 321,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        let mut handshake_json = serde_json::to_string(&handshake).unwrap();
        handshake_json.push('\n');
        write1.write_all(handshake_json.as_bytes()).await.unwrap();

        line.clear();
        reader1.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::ListSessions
        ));
        let mut list_json = serde_json::to_string(&DaemonResponse::ListSessionsOk {
            epoch: 321,
            sessions: Vec::new(),
        })
        .unwrap();
        list_json.push('\n');
        write1.write_all(list_json.as_bytes()).await.unwrap();

        line.clear();
        reader1.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Write { .. }
        ));
        drop(write1);
        drop(reader1);

        match tokio::time::timeout(Duration::from_millis(400), listener.accept()).await {
            Ok(Ok((stream2, _))) => {
                let (read2, mut write2) = stream2.into_split();
                let mut reader2 = BufReader::new(read2);
                line.clear();
                reader2.read_line(&mut line).await.unwrap();
                assert!(matches!(
                    serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
                    DaemonRequest::Handshake { .. }
                ));
                write2.write_all(handshake_json.as_bytes()).await.unwrap();
                line.clear();
                reader2.read_line(&mut line).await.unwrap();
                assert!(matches!(
                    serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
                    DaemonRequest::Write { .. }
                ));
                let mut response = serde_json::to_string(&DaemonResponse::WriteOk).unwrap();
                response.push('\n');
                write2.write_all(response.as_bytes()).await.unwrap();
                true
            }
            _ => false,
        }
    });

    let client = DaemonClient::new_with_socket(socket_path);
    client
        .send_request(DaemonRequest::ListSessions)
        .await
        .expect("prime persistent connection");

    let result = client
        .send_request(DaemonRequest::Write {
            session_id: "ambiguous-session".into(),
            data: b"echo once\n".to_vec(),
            expected_conversation_id: None,
        })
        .await;
    let resent = server_task.await.unwrap();
    let error = result.expect_err("mutating request with lost response must be ambiguous");

    assert!(
        !resent,
        "mutating request must not be re-sent after delivery became ambiguous"
    );
    assert_eq!(error.code, IpcErrorCode::IoError);
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("type"))
            .and_then(|value| value.as_str()),
        Some("ambiguousDelivery")
    );
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("requestType"))
            .and_then(|value| value.as_str()),
        Some("write")
    );
}

#[tokio::test]
async fn test_retry_safe_read_is_retried_after_ambiguous_delivery() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("test_ambiguous_read.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let server_task = tokio::spawn(async move {
        let (stream1, _) = listener.accept().await.unwrap();
        let (read1, mut write1) = stream1.into_split();
        let mut reader1 = BufReader::new(read1);
        let mut line = String::new();

        reader1.read_line(&mut line).await.unwrap();
        let handshake = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: std::process::id(),
            epoch: 654,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            // Legacy mock daemon does not advertise split admission.
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        };
        let mut handshake_json = serde_json::to_string(&handshake).unwrap();
        handshake_json.push('\n');
        write1.write_all(handshake_json.as_bytes()).await.unwrap();

        line.clear();
        reader1.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::ListSessions
        ));
        let mut list_json = serde_json::to_string(&DaemonResponse::ListSessionsOk {
            epoch: 654,
            sessions: Vec::new(),
        })
        .unwrap();
        list_json.push('\n');
        write1.write_all(list_json.as_bytes()).await.unwrap();

        line.clear();
        reader1.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Ping
        ));
        drop(write1);
        drop(reader1);

        let (stream2, _) = listener.accept().await.unwrap();
        let (read2, mut write2) = stream2.into_split();
        let mut reader2 = BufReader::new(read2);
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Handshake { .. }
        ));
        write2.write_all(handshake_json.as_bytes()).await.unwrap();
        line.clear();
        reader2.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Ping
        ));
        let mut pong = serde_json::to_string(&DaemonResponse::Pong).unwrap();
        pong.push('\n');
        write2.write_all(pong.as_bytes()).await.unwrap();
    });

    let client = DaemonClient::new_with_socket(socket_path);
    client
        .send_request(DaemonRequest::ListSessions)
        .await
        .expect("prime persistent connection");
    let response = client.send_request(DaemonRequest::Ping).await.unwrap();
    assert!(matches!(response, DaemonResponse::Pong));
    server_task.await.unwrap();
}

#[test]
fn test_client_rejects_symlinked_socket_before_connecting() {
    let dir = tempdir().unwrap();
    fs::set_permissions(
        dir.path(),
        <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
    )
    .unwrap();
    let real_socket = dir.path().join("real.sock");
    let symlinked_socket = dir.path().join("daemon.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&real_socket).unwrap();
    symlink(&real_socket, &symlinked_socket).unwrap();
    let current_uid = unsafe { libc::getuid() };

    let error = DaemonClient::validate_existing_socket_path_for_uid(&symlinked_socket, current_uid)
        .expect_err("symlinked daemon socket must be rejected before connect");
    assert_eq!(error.code, IpcErrorCode::IoError);
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("type"))
            .and_then(|value| value.as_str()),
        Some("daemonSocketTrustValidation")
    );
    assert!(error.message.contains("symlink"));
}

#[test]
fn test_client_rejects_wrong_uid_runtime_dir_before_connecting() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("daemon.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    let current_uid = unsafe { libc::getuid() };
    let wrong_uid = current_uid.wrapping_add(1);

    let error = DaemonClient::validate_existing_socket_path_for_uid(&socket_path, wrong_uid)
        .expect_err("wrong-UID runtime directory must be rejected");
    assert_eq!(error.code, IpcErrorCode::IoError);
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("type"))
            .and_then(|value| value.as_str()),
        Some("daemonSocketTrustValidation")
    );
    assert!(error.message.contains("owned by UID"));
}

#[test]
fn test_attach_session_not_found_exact_match() {
    let err = parse_attach_error_response(
        "Session 'test-id' not found".to_string(),
        None,
        None,
        "test-id",
    );
    assert_eq!(err.code, IpcErrorCode::SessionNotFound);
    assert_eq!(err.message, "Session 'test-id' not found");
    let details = err.details.expect("expected details");
    assert_eq!(
        details.get("source").and_then(|v| v.as_str()),
        Some("daemon_attach")
    );
    assert_eq!(
        details.get("kind").and_then(|v| v.as_str()),
        Some("session_not_found")
    );
    assert_eq!(
        details.get("sessionId").and_then(|v| v.as_str()),
        Some("test-id")
    );

    let pty_err = parse_attach_error_response(
        "PTY session 'test-id' not found".to_string(),
        None,
        None,
        "test-id",
    );
    assert_eq!(pty_err.code, IpcErrorCode::SessionNotFound);
    assert_eq!(pty_err.message, "PTY session 'test-id' not found");
    let pty_details = pty_err.details.expect("expected details");
    assert_eq!(
        pty_details.get("source").and_then(|v| v.as_str()),
        Some("daemon_attach")
    );
    assert_eq!(
        pty_details.get("kind").and_then(|v| v.as_str()),
        Some("session_not_found")
    );
    assert_eq!(
        pty_details.get("sessionId").and_then(|v| v.as_str()),
        Some("test-id")
    );

    let wrong_id = parse_attach_error_response(
        "Session 'other-id' not found".to_string(),
        None,
        None,
        "test-id",
    );
    assert_eq!(wrong_id.code, IpcErrorCode::InternalError);
    assert_eq!(wrong_id.message, "Session 'other-id' not found");
    assert!(wrong_id.details.is_none());

    let arbitrary =
        parse_attach_error_response("Internal server error".to_string(), None, None, "test-id");
    assert_eq!(arbitrary.code, IpcErrorCode::InternalError);
    assert_eq!(arbitrary.message, "Internal server error");
    assert!(arbitrary.details.is_none());
}

#[test]
fn test_attach_malformed_overlapping_not_found_message_does_not_panic() {
    // "Session ' not found" has length 19; prefix is 9, suffix is 10.
    // In the old code, slicing [9..19-10] was [9..9] or would panic on shorter overlapping messages.
    let err = parse_attach_error_response("Session ' not found".to_string(), None, None, "test-id");
    assert_eq!(err.code, IpcErrorCode::InternalError);
    assert!(err.details.is_none());
}

#[test]
fn test_p07_attach_error_with_structured_session_not_found_ignores_divergent_message() {
    // P07 regression: When daemon sends SESSION_NOT_FOUND via structured wire response, but message
    // text is divergent (e.g. localized or from different PTY backend),
    // it must classify as SessionNotFound, NOT InternalError.
    let err = parse_attach_error_response(
        "Terminal process terminated unexpectedly".to_string(),
        Some("SESSION_NOT_FOUND".to_string()),
        Some(serde_json::json!({
            "source": "daemon_attach",
            "kind": "session_not_found",
            "sessionId": "test-id",
        })),
        "test-id",
    );
    assert_eq!(err.code, IpcErrorCode::SessionNotFound);
    assert_ne!(err.code, IpcErrorCode::InternalError);
    assert_eq!(err.message, "Terminal process terminated unexpectedly");
    let details = err.details.expect("expected details");
    assert_eq!(
        details.get("source").and_then(|v| v.as_str()),
        Some("daemon_attach")
    );
    assert_eq!(
        details.get("sessionId").and_then(|v| v.as_str()),
        Some("test-id")
    );
}

#[test]
fn worktree_mutations_are_never_blindly_resent() {
    let worktree = crate::worktree::WorktreeIdentity {
        ws_id: "ws".into(),
        slug: "feature".into(),
    };
    for request in [
        DaemonRequest::CreateWorktree {
            workspace_id: "ws".into(),
            worktree: worktree.clone(),
            base_ref: None,
        },
        DaemonRequest::DeleteWorktree {
            workspace_id: "ws".into(),
            worktree,
            delete_branch: false,
            destructive: false,
        },
    ] {
        assert!(!request_is_retry_safe(&request));
        let error = ambiguous_delivery_error(&request, &IpcError::internal("lost reply"));
        assert_eq!(
            error.details.unwrap()["requestType"],
            request_type_name(&request)
        );
    }
}

#[test]
fn test_remote_session_details_and_retry_are_retry_safe() {
    let selection_req = DaemonRequest::RemoteSetActiveSelection {
        ssh_store_path: None,
        selection: Some(RemoteActiveDesktopSelection {
            workspace_id: Some("ws".into()),
            worktree_slug: None,
            worktree_label: None,
            session_id: None,
            tab_id: None,
            terminal_tabs: Vec::new(),
            attention_inventory: Vec::new(),
            session_attention: Vec::new(),
        }),
    };
    assert!(request_is_retry_safe(&selection_req));

    let details_req = DaemonRequest::RemoteSessionDetails {
        session_id: "test-remote-session".into(),
    };
    assert!(request_is_retry_safe(&details_req));

    let retry_req = DaemonRequest::RetryRemoteSession {
        session_id: "test-remote-session".into(),
    };
    assert!(request_is_retry_safe(&retry_req));
}

#[test]
fn test_protocol_mismatch_uses_stable_typed_code_and_versions() {
    let error = daemon_protocol_mismatch_error(DAEMON_PROTOCOL_VERSION, 2);
    assert_eq!(error.code, IpcErrorCode::DaemonProtocolMismatch);
    assert_eq!(error.message, "Ferryx daemon protocol version mismatch");
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("expectedVersion"))
            .and_then(serde_json::Value::as_u64),
        Some(u64::from(DAEMON_PROTOCOL_VERSION))
    );
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("receivedVersion"))
            .and_then(serde_json::Value::as_u64),
        Some(2)
    );
}

/// Only the predecessor's busy commit refusal is retried, at 10/30/60 s and at most three
/// times; a takeover, any other abort code or an unknown result ends the attempt.
#[test]
fn handover_retry_delay_retries_only_a_busy_commit_three_times() {
    let busy = HandoverResult::Aborted(crate::daemon::handover::HANDOVER_BUSY.to_string());
    let delays: Vec<_> = (0..4)
        .map(|done| handover_retry_delay(&busy, done, &HANDOVER_BUSY_RETRY_DELAYS))
        .collect();
    assert_eq!(
        delays,
        vec![
            Some(Duration::from_secs(10)),
            Some(Duration::from_secs(30)),
            Some(Duration::from_secs(60)),
            None,
        ]
    );
    for settled in [
        HandoverResult::TookOver,
        HandoverResult::Unknown,
        HandoverResult::Aborted(crate::daemon::handover_request::OUTCOME_ABORTED.to_string()),
    ] {
        assert_eq!(
            handover_retry_delay(&settled, 0, &HANDOVER_BUSY_RETRY_DELAYS),
            None,
            "{settled:?}"
        );
    }
}

#[test]
fn test_should_request_upgrade_all_branches() {
    // Version mismatch -> true
    assert!(should_request_upgrade(
        Some("2026.831.1"),
        "2026.902.2",
        None,
        None
    ));
    assert!(should_request_upgrade(
        Some("2026.902.1"),
        "2026.902.2",
        None,
        None
    ));
    // Version identical -> false
    assert!(!should_request_upgrade(
        Some("2026.902.2"),
        "2026.902.2",
        None,
        None
    ));

    // Version None (legacy daemon) -> fallback to mtime
    assert!(should_request_upgrade(
        None,
        "2026.902.2",
        Some(1000),
        Some(2000)
    ));
    assert!(!should_request_upgrade(
        None,
        "2026.902.2",
        Some(2000),
        Some(2000)
    ));
    assert!(!should_request_upgrade(
        None,
        "2026.902.2",
        Some(3000),
        Some(2000)
    ));
    assert!(!should_request_upgrade(
        None,
        "2026.902.2",
        None,
        Some(2000)
    ));
    assert!(!should_request_upgrade(
        None,
        "2026.902.2",
        Some(1000),
        None
    ));
    assert!(!should_request_upgrade(None, "2026.902.2", None, None));
}

#[test]
fn an_unparseable_version_never_requests_a_downgrade() {
    // A newer daemon binary on disk than the GUI's: no upgrade, whatever the strings say.
    assert!(!should_request_upgrade(
        Some("2026.927.1-beta"),
        "2026.926.1-beta",
        Some(2000),
        Some(1000)
    ));
    // Unparseable and no mtimes to order the builds: stay put.
    assert!(!should_request_upgrade(
        Some("2026.927.1-beta"),
        "2026.926.1-beta",
        None,
        None
    ));
    // Unparseable, but the GUI's binary is strictly newer on disk: upgrade.
    assert!(should_request_upgrade(
        Some("2026.926.1-beta"),
        "2026.927.1-beta",
        Some(1000),
        Some(2000)
    ));
    // Parseable versions keep ordering by CalVer, never by mtime.
    assert!(!should_request_upgrade(
        Some("2026.927.1"),
        "2026.926.1",
        Some(1000),
        Some(2000)
    ));
}

#[test]
fn a_busy_daemon_that_kills_exported_sessions_is_never_handed_over() {
    // The running 2026.926.x daemons kill the sessions they export: replace them only idle.
    assert!(handover_would_lose_sessions(Some("2026.926.2"), 3, true));
    assert!(!handover_would_lose_sessions(Some("2026.926.2"), 0, true));
    // A version that preserves exported sessions may be handed over while busy.
    assert!(!handover_would_lose_sessions(Some("2026.927.1"), 3, true));
    assert!(!handover_would_lose_sessions(Some("2026.1001.1"), 3, true));
    // No version, or one that cannot be ordered, cannot prove it preserves them.
    assert!(handover_would_lose_sessions(None, 3, true));
    assert!(handover_would_lose_sessions(Some("dev-local"), 3, true));
}

/// The 2026-12-06 handover replaced a `2026.1204.2` daemon that passed the version check and
/// still lost all 14 sessions it served, because no keeper held their PTY masters. The version
/// gate alone accepted it; this pins the keeper requirement that the incident proved necessary.
#[test]
fn a_daemon_without_a_live_keeper_is_never_handed_over_while_busy() {
    // A session-preserving version is still lossy when no keeper owns the masters.
    assert!(handover_would_lose_sessions(Some("2026.1204.2"), 14, false));
    assert!(handover_would_lose_sessions(Some("2026.1205.1"), 14, false));
    assert!(handover_would_lose_sessions(Some("2026.927.1"), 1, false));
    // An idle daemon is replaceable regardless: it exports nothing to lose.
    assert!(!handover_would_lose_sessions(Some("2026.1204.2"), 0, false));
}

/// A handover that destroyed 26 of 37 live sessions started here: an older GUI reconnecting to
/// the freshly upgraded daemon asked for ANOTHER upgrade, because the comparison was `!=`
/// rather than "am I newer". The second hop killed sessions the first had not yet adopted.
#[test]
fn an_older_binary_never_requests_an_upgrade_from_a_newer_daemon() {
    // Older client, newer daemon: must NOT trigger a downgrade hop.
    assert!(!should_request_upgrade(
        Some("2026.925.9"),
        "2026.925.8",
        None,
        None
    ));
    assert!(!should_request_upgrade(
        Some("2026.926.1"),
        "2026.925.9",
        None,
        None
    ));
    assert!(!should_request_upgrade(
        Some("2027.101.1"),
        "2026.925.9",
        None,
        None
    ));

    // The forward direction still upgrades.
    assert!(should_request_upgrade(
        Some("2026.925.8"),
        "2026.925.9",
        None,
        None
    ));

    // Component width differences order numerically, not lexicographically:
    // "2026.925.10" is newer than "2026.925.9" even though it sorts earlier as a string.
    assert!(should_request_upgrade(
        Some("2026.925.9"),
        "2026.925.10",
        None,
        None
    ));
    assert!(!should_request_upgrade(
        Some("2026.925.10"),
        "2026.925.9",
        None,
        None
    ));

    // A non-numeric build string cannot be ordered by version, so only a strictly newer
    // binary on disk may upgrade; without mtimes to compare, nothing does.
    assert!(!should_request_upgrade(
        Some("dev-local"),
        "2026.925.9",
        None,
        None
    ));
    assert!(should_request_upgrade(
        Some("dev-local"),
        "2026.925.9",
        Some(1000),
        Some(2000)
    ));
    assert!(!should_request_upgrade(
        Some("dev-local"),
        "dev-local",
        None,
        None
    ));
}

#[tokio::test]
async fn test_daemon_client_has_spawn_lock_for_single_flight() {
    let client = DaemonClient::new();
    // Verifies the single-flight spawn_lock is instantiated and functions cleanly
    let guard = client.spawn_lock.try_lock();
    assert!(
        guard.is_ok(),
        "spawn_lock must be available on construction"
    );
    drop(guard);
}

#[tokio::test]
async fn test_client_attach_retains_write_half_until_abort() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncReadExt;
    let dir = tempfile::Builder::new()
        .prefix("fx-client")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_path = dir.path().join("client_attach.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();
    let (abort_signal_tx, abort_signal_rx) = tokio::sync::oneshot::channel();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut read, mut write) = stream.into_split();
        let mut line = String::new();
        let mut reader = BufReader::new(&mut read);

        // Handshake
        reader.read_line(&mut line).await.unwrap();
        assert!(line.contains("handshake"));
        write
            .write_all(
                format!(
                    "{{\"type\":\"handshakeOk\",\"version\":{},\"pid\":1,\"epoch\":1}}\n",
                    DAEMON_PROTOCOL_VERSION
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        // Attach
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.contains("attach"));
        write.write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"s1\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}\n").await.unwrap();

        // Wait for test to confirm attach() has returned
        abort_signal_rx.await.unwrap();

        // Now read from the client socket. It must observe EOF once stream_task is aborted.
        let mut buf = [0u8; 1];
        let n = read.read(&mut buf).await.unwrap();
        assert_eq!(
            n, 0,
            "client socket write side must close when stream_task is aborted"
        );
        let _ = server_done_tx.send(());
    });

    let client = DaemonClient::new_with_socket(socket_path);
    let attachment = client.attach("s1", None).await.expect("attach succeeds");

    // Signal server that attach has completed and write_half should be retained in stream_task
    abort_signal_tx.send(()).unwrap();

    // Aborting the stream_task drops _keepalive (write_half)
    attachment.stream_task.abort();

    let res = tokio::time::timeout(Duration::from_secs(2), server_done_rx).await;
    assert!(
        res.is_ok(),
        "server must observe EOF within timeout after stream_task.abort()"
    );

    server_task.await.unwrap();
}

/// Todo 18: the client always asks for binary frames and decodes whatever the `AttachOk`
/// acknowledged. A daemon that ignores the field (N-1, or a legacy-peer route) answers without
/// the acknowledgement and its JSON stream still decodes; an acknowledging daemon's binary
/// frames decode even when they arrive in the same read as the answer line.
#[tokio::test]
async fn attach_decodes_json_without_the_acknowledgement_and_binary_with_it() {
    use crate::daemon::protocol::encode_daemon_stream_message;
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("binary_attach.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let output = |data: &'static [u8]| DaemonStreamMessage::Output {
        session_id: "s1".into(),
        sequence: 2,
        data: data.into(),
        metrics_read_unix_micros: None,
    };
    let exit = DaemonStreamMessage::Exit {
        session_id: "s1".into(),
        exit_code: Some(3),
        exit_reason: None,
        incarnation: None,
    };

    let server_exit = exit.clone();
    let server_task = tokio::spawn(async move {
        for acknowledge in [false, true] {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
                DaemonRequest::Handshake { .. }
            ));
            write_half
                    .write_all(
                        format!(
                            "{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
                DaemonRequest::Attach {
                    binary_output: true,
                    ..
                }
            ));
            let mut wire = serde_json::to_vec(&DaemonResponse::AttachOk {
                epoch: 1,
                session_id: "s1".into(),
                start_sequence: None,
                end_sequence: None,
                gap: None,
                history: Bytes::new(),
                pty_cols: None,
                pty_rows: None,
                history_segments: Vec::new(),
                remote_generation: None,
                binary_output: acknowledge,
                vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
            })
            .unwrap();
            wire.push(b'\n');
            let data: &'static [u8] = if acknowledge {
                b"binary\n\x00\xff"
            } else {
                b"json"
            };
            for message in [output(data), server_exit.clone()] {
                encode_daemon_stream_message(&message, acknowledge, &mut wire).unwrap();
            }
            write_half.write_all(&wire).await.unwrap();
            // Hold the connection open until the client has read everything.
            let _ = reader.read_line(&mut line).await;
        }
    });

    let client = DaemonClient::new_with_socket(socket_path);
    for expected in [b"json".as_slice(), b"binary\n\x00\xff".as_slice()] {
        let mut attachment = client.attach("s1", None).await.expect("attach succeeds");
        let first = tokio::time::timeout(Duration::from_secs(5), attachment.messages.recv())
            .await
            .expect("output within bound")
            .expect("output frame");
        assert!(
            matches!(&first, DaemonStreamMessage::Output { data, sequence: 2, .. } if data.as_ref() == expected),
            "{first:?}"
        );
        let second = tokio::time::timeout(Duration::from_secs(5), attachment.messages.recv())
            .await
            .expect("exit within bound")
            .expect("exit frame");
        assert_eq!(second, exit);
        attachment.stream_task.abort();
    }
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("mock daemon finished")
        .unwrap();
}

/// The client asks for its history once. A daemon that honours `historyAsSegments` leaves the
/// flat history out of the `AttachOk` and of every lag replay, and the client rebuilds it from
/// the segments.
#[tokio::test]
async fn attach_rebuilds_history_left_out_of_a_segmented_answer() {
    use crate::daemon::protocol::{encode_daemon_stream_message, HistorySegmentWire};
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("segmented_attach.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let segments = || {
        vec![
            HistorySegmentWire {
                cols: Some(80),
                rows: Some(24),
                bytes: Bytes::from_static(b"before "),
            },
            HistorySegmentWire {
                cols: Some(120),
                rows: Some(40),
                bytes: Bytes::from_static(b"after"),
            },
        ]
    };

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        write_half
                .write_all(
                    format!(
                        "{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Attach {
                history_as_segments: true,
                ..
            }
        ));
        let mut wire = serde_json::to_vec(&DaemonResponse::AttachOk {
            epoch: 1,
            session_id: "s1".into(),
            start_sequence: Some(1),
            end_sequence: Some(3),
            gap: None,
            history: Bytes::new(),
            pty_cols: None,
            pty_rows: None,
            history_segments: segments(),
            remote_generation: None,
            binary_output: false,
            vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
        })
        .unwrap();
        wire.push(b'\n');
        let replay = DaemonStreamMessage::Lagged {
            session_id: "s1".into(),
            requested_after_sequence: 3,
            available_from_sequence: 1,
            start_sequence: Some(1),
            end_sequence: Some(5),
            history: Bytes::new(),
            segments: segments(),
            replay_is_delta: Some(false),
        };
        encode_daemon_stream_message(&replay, false, &mut wire).unwrap();
        write_half.write_all(&wire).await.unwrap();
        // Hold the connection open until the client has read everything.
        let _ = reader.read_line(&mut line).await;
    });

    let client = DaemonClient::new_with_socket(socket_path);
    let mut attachment = client.attach("s1", None).await.expect("attach succeeds");
    assert_eq!(attachment.history.as_ref(), b"before after");
    let rebuilt: Vec<_> = attachment
        .history_segments
        .iter()
        .map(|segment| (segment.cols, segment.bytes.as_slice()))
        .collect();
    assert_eq!(
        rebuilt,
        vec![
            (Some(80), b"before ".as_slice()),
            (Some(120), b"after".as_slice())
        ]
    );
    let replay = tokio::time::timeout(Duration::from_secs(5), attachment.messages.recv())
        .await
        .expect("replay within bound")
        .expect("replay frame");
    assert!(
        matches!(&replay, DaemonStreamMessage::Lagged { history, segments, .. } if history.as_ref() == b"before after" && segments.len() == 2),
        "{replay:?}"
    );
    attachment.stream_task.abort();
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("mock daemon finished")
        .unwrap();
}

/// Idle DAG transport teardown: after the consumer drops the receiver and
/// without any stream frame ever arriving, the spawned reader must send
/// UnsubscribeDag and close the owned connection on its own.
#[tokio::test]
async fn test_subscribe_dag_releases_idle_transport_when_receiver_dropped() {
    let dir = tempdir().unwrap();
    let socket_path = dir.path().join("dag_idle_cancel.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let (subscribed_tx, subscribed_rx) = oneshot::channel::<()>();
    let (teardown_tx, teardown_rx) = oneshot::channel::<(String, String)>();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::Handshake { .. }
        ));
        write_half
                .write_all(
                    format!(
                        "{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1,\"daemonVersion\":\"test\"}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
            DaemonRequest::SubscribeDag { .. }
        ));
        write_half
            .write_all(b"{\"type\":\"subscribeDagOk\"}\n")
            .await
            .unwrap();
        let _ = subscribed_tx.send(());

        // Never emit a stream frame: teardown must be driven purely by the
        // consumer dropping the receiver.
        line.clear();
        let n = reader.read_line(&mut line).await.unwrap();
        assert_ne!(n, 0, "transport closed without sending UnsubscribeDag");
        let observed = match serde_json::from_str::<DaemonRequest>(line.trim()).unwrap() {
            DaemonRequest::UnsubscribeDag {
                workspace_id,
                project_path,
            } => (workspace_id, project_path),
            other => panic!("unexpected request after cancellation: {other:?}"),
        };

        // The owned connection must also be released, not merely unsubscribed.
        line.clear();
        assert_eq!(
            reader.read_line(&mut line).await.unwrap(),
            0,
            "client must close the owned DAG connection after unsubscribing"
        );
        let _ = teardown_tx.send(observed);
    });

    let client = DaemonClient::new_with_socket(socket_path);
    let rx = client
        .subscribe_dag("ws-idle", "/paired/project")
        .await
        .expect("dag subscription succeeds");

    tokio::time::timeout(Duration::from_secs(5), subscribed_rx)
        .await
        .expect("daemon acknowledges subscription within timeout")
        .expect("subscription signal delivered");

    drop(rx);

    let (workspace_id, project_path) = tokio::time::timeout(Duration::from_secs(5), teardown_rx)
        .await
        .expect("idle DAG transport must tear down after receiver drop")
        .expect("teardown signal delivered");
    assert_eq!(workspace_id, "ws-idle");
    assert_eq!(project_path, "/paired/project");

    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("fake daemon completes within timeout")
        .unwrap();
}
