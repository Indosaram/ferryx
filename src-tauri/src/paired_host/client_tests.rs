//! `src-tauri`-dependent integration tests for `paired_host::client` that exercise
//! `DaemonServer`, `remote::workspace_api`, `agent_control_service::forward_code`, and
//! `agent_control::events::AgentEventBus`. Pure unit tests live in `ferryx-paired-host-runtime`.

use super::client::*;
use super::inventory::HostView;
use super::service::PairedHostService;
use super::test_e2e_relay::MockE2eRelay;
use crate::remote::machine_protocol as m;
use axum::{
    routing::{get, post},
    Json, Router,
};
use reqwest::Method;
use serde_json::json;

fn caps(machine: &str) -> serde_json::Value {
    json!({"apiVersion":1,"machineId":machine,"daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["directoryBrowseV1","machineWorkspaceV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})
}

async fn fixture(extra: Router) -> (tempfile::TempDir, PairedHostService, HostView, MockE2eRelay) {
    fixture_identity_capabilities(
        extra,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Vec::new(),
    )
    .await
}

async fn fixture_identity_capabilities(
    extra: Router,
    wrong: std::sync::Arc<std::sync::atomic::AtomicBool>,
    capabilities: Vec<&'static str>,
) -> (tempfile::TempDir, PairedHostService, HostView, MockE2eRelay) {
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let gateway = Router::new()
        .route(
            "/api/v1/capabilities",
            get(move || {
                let wrong = wrong.clone();
                let capabilities = capabilities.clone();
                async move {
                    let mut value = caps(if wrong.load(std::sync::atomic::Ordering::SeqCst) {
                        "b"
                    } else {
                        "a"
                    });
                    value["capabilities"]
                        .as_array_mut()
                        .unwrap()
                        .extend(capabilities.into_iter().map(|capability| json!(capability)));
                    Json(value)
                }
            }),
        )
        .merge(extra);
    let relay = MockE2eRelay::spawn("a", gateway).await;
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    (root, service, host, relay)
}

fn request(host: &HostView, operation: Operation) -> OperationRequest {
    OperationRequest {
        host_id: host.host_id.clone(),
        generation: host.generation,
        operation,
    }
}

async fn cleanup(root: tempfile::TempDir, relay: MockE2eRelay) {
    relay.shutdown().await;
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn real_machine_catalog_replay_checks_digest_and_preserves_metadata() {
    use crate::{
        daemon::server::DaemonServer,
        remote::{
            auth::{DeviceAccessScope, DevicePermission},
            workspace_api,
        },
    };
    let (root, plain, server) = ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().unwrap();
        let plain = root.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let server = DaemonServer::new_with_paths(
            Some(root.path().join("remote/config")),
            Some(root.path().join("remote/auth")),
        );
        Ok((root, plain, server))
    })
    .await
    .unwrap();
    let state = server.remote_state().clone();
    let auth = state.auth_manager.clone();
    let (token, _device) = ferryx_foundation::blocking::run_blocking(move || {
        let pin = auth
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .unwrap();
        Ok(auth.exchange_pairing_code(&pin, "native fixture").unwrap())
    })
    .await
    .unwrap();
    let gateway = Router::new()
        .route(
            "/api/v1/workspace/projects",
            get(workspace_api::list).post(workspace_api::register),
        )
        .route(
            "/api/v1/workspace/operations/{id}",
            get(workspace_api::operation),
        )
        .with_state(state.clone())
        .route("/api/v1/capabilities", get(|| async { Json(caps("a")) }));
    let relay = MockE2eRelay::spawn("a", gateway).await;
    let service = PairedHostService::open_test_loopback(root.path().join("native"));
    let host = relay.pair_with(&service, &token).await;
    let id = uuid::Uuid::new_v4().to_string();
    let client = MachineClient::new();
    let operation = Operation::RegisterProject {
        request: m::RegisterRequest {
            request_id: id.clone(),
            repo_path: plain.to_str().unwrap().into(),
        },
    };
    let first = client
        .execute(&service, request(&host, operation.clone()))
        .await
        .unwrap();
    let replay = client
        .execute(&service, request(&host, operation))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::to_value(&replay).unwrap()
    );
    let error = client
        .execute(
            &service,
            request(
                &host,
                Operation::RegisterProject {
                    request: m::RegisterRequest {
                        request_id: id,
                        repo_path: "/".into(),
                    },
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "REQUEST_CONFLICT");
    let rows = client
        .execute(&service, request(&host, Operation::Projects))
        .await
        .unwrap();
    let OperationResult::Projects(rows) = rows.result else {
        panic!("project result")
    };
    assert_eq!(rows.projects.len(), 1);
    let OperationResult::RegisterProject(project) = first.result else {
        panic!("registration result")
    };
    assert_eq!(rows.projects[0], project);
    assert!(project.metadata.git_root.is_none());
    drop(state);
    drop(server);
    drop(service);
    cleanup(root, relay).await;
}

/// An acknowledgement to a host that does not advertise `agentControlAckV1` is never sent, and
/// the caller sees `UNSUPPORTED`.
#[tokio::test]
async fn an_old_paired_host_without_ack_capability_refuses_unsupported() {
    let ack = Operation::AgentControl {
        op: ferryx_agent_control_proto::AgentControlOp::Acknowledge {
            session_id: "s-1".into(),
            expected_episode: None,
        },
        fence: None,
    };
    let route = ack.route().expect("ack route");
    assert_eq!(route.capability, Some("agentControlAckV1"));
    assert_eq!(
        route.segments,
        vec!["agent-control", "sessions", "s-1", "ack"]
    );
    assert_eq!(route.method, Method::POST);
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let ack_route = Router::new().route(
        "/api/v1/agent-control/sessions/s-1/ack",
        post(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"session": {"sessionId": "s-1", "read": true}}))
            }
        }),
    );
    // The fixture host advertises no agent-control capability, like a host from before acks.
    let (root, service, host, task) = fixture(ack_route).await;
    let error = MachineClient::new()
        .execute(&service, request(&host, ack))
        .await
        .unwrap_err();
    cleanup(root, task).await;
    assert_eq!(error.code, "PAIRED_HOST_CAPABILITY_UNAVAILABLE");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing was forwarded"
    );
    assert_eq!(
        crate::remote::server::agent_control_service::forward_code(&error.code),
        "UNSUPPORTED"
    );
}

#[tokio::test]
async fn delayed_paired_http_ack_does_not_read_a_newer_episode() {
    let bus = std::sync::Arc::new(crate::agent_control::events::AgentEventBus::new(8));
    let draft = |state, prompt_id| crate::agent_control::events::ObservationDraft {
        session_id: "s-1".into(),
        state,
        state_source: ferryx_agent_control_proto::AgentStateSource::Provider,
        tier: ferryx_agent_control_proto::AgentTier::Native,
        prompt_id,
        kind: None,
        screen_revision: None,
        workspace_id: None,
        outcome: None,
        lease_expires_at_ms: None,
        interrupted: false,
    };
    bus.publish(draft(
        ferryx_agent_control_proto::AgentControlState::Blocked,
        Some("a".into()),
    ));
    let expected = bus.episode_id("s-1").unwrap();
    bus.publish(draft(
        ferryx_agent_control_proto::AgentControlState::Working,
        None,
    ));
    bus.publish(draft(
        ferryx_agent_control_proto::AgentControlState::Idle,
        None,
    ));
    let peer_bus = bus.clone();
    let extra = Router::new().route(
        "/api/v1/agent-control/sessions/s-1/ack",
        post(move |Json(body): Json<serde_json::Value>| {
            let peer_bus = peer_bus.clone();
            async move {
                peer_bus.acknowledge_episode("s-1", body["expectedEpisode"].as_str());
                Json(json!({"session": {"sessionId": "s-1", "read": peer_bus.read_state("s-1")}}))
            }
        }),
    );
    let (root, service, host, task) = fixture_identity_capabilities(
        extra,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        vec!["agentControlAckV1", "agentControlEpisodeAckV1"],
    )
    .await;
    MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::AgentControl {
                    op: ferryx_agent_control_proto::AgentControlOp::Acknowledge {
                        session_id: "s-1".into(),
                        expected_episode: Some(expected),
                    },
                    fence: None,
                },
            ),
        )
        .await
        .unwrap();
    assert!(!bus.read_state("s-1"));
    cleanup(root, task).await;
}
