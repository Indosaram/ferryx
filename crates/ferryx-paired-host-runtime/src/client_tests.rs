use super::super::service::Secret;
use super::super::test_e2e_relay::MockE2eRelay;
use super::*;
use axum::{
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::json;
fn caps(machine: &str) -> serde_json::Value {
    json!({"apiVersion":1,"machineId":machine,"daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["directoryBrowseV1","machineWorkspaceV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})
}
async fn fixture(extra: Router) -> (tempfile::TempDir, PairedHostService, HostView, MockE2eRelay) {
    fixture_identity(
        extra,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await
}
async fn fixture_identity(
    extra: Router,
    wrong: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (tempfile::TempDir, PairedHostService, HostView, MockE2eRelay) {
    fixture_identity_capabilities(extra, wrong, Vec::new()).await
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
async fn real_http_non_json_redirect_and_body_limit() {
    for (mode, expected) in [
        (0, "HOST_UNAVAILABLE"),
        (1, "PAIRED_HOST_REDIRECT_REJECTED"),
        (2, "PAYLOAD_TOO_LARGE"),
        (3, "PAIRED_HOST_INVALID_RESPONSE"),
    ] {
        let route = Router::new().route(
            "/api/v1/fs/directories",
            get(move |headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                match mode {
                    0 => {
                        (axum::http::StatusCode::BAD_GATEWAY, "private relay error").into_response()
                    }
                    1 => axum::response::Redirect::temporary("http://127.0.0.1:1/stolen")
                        .into_response(),
                    2 => (
                        [("content-type", "application/json")],
                        "x".repeat(m::DIRECTORY_JSON_MAX_BYTES + 1),
                    )
                        .into_response(),
                    _ => (axum::http::StatusCode::OK, "private relay non-json").into_response(),
                }
            }),
        );
        let (root, service, host, task) = fixture(route).await;
        let error = MachineClient::new()
            .execute(
                &service,
                request(
                    &host,
                    Operation::Directories {
                        path: Some("/space ?&雪".into()),
                        include_hidden: true,
                    },
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, expected);
        assert!(!format!("{error:?}").contains("private relay"));
        cleanup(root, task).await;
    }
}
#[tokio::test]
async fn paired_client_treats_aborted_body_as_transport_error() {
    // A streaming relay answers 200 before the body is complete; when the host is lost mid-body
    // the body aborts, which must be a transport failure and never a decoded partial payload.
    let route = Router::new().route(
        "/api/v1/fs/directories",
        get(|| async {
            let partial = futures_util::stream::iter([
                Ok(axum::body::Bytes::from_static(br#"{"entries":[{"name":"#)),
                Err(std::io::Error::other("host lost mid-body")),
            ]);
            (
                [("content-type", "application/json")],
                axum::body::Body::from_stream(partial),
            )
                .into_response()
        }),
    );
    let (root, service, host, task) = fixture(route).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::Directories {
                    path: Some("/".into()),
                    include_hidden: false,
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "HOST_UNAVAILABLE");
    cleanup(root, task).await;
}
#[tokio::test]
async fn http_non_2xx_preserves_status_for_non_json_and_malformed_json() {
    for (status_code, content_type_header, body, expected_code, expected_class, retryable) in [
        (
            axum::http::StatusCode::NOT_FOUND,
            None,
            "not found without content-type",
            "NOT_FOUND",
            "none",
            false,
        ),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("text/plain"),
            "plain 404 from proxy",
            "NOT_FOUND",
            "text",
            false,
        ),
        (
            axum::http::StatusCode::BAD_GATEWAY,
            Some("text/html"),
            "<html>502 Bad Gateway</html>",
            "HOST_UNAVAILABLE",
            "text",
            false,
        ),
        (
            axum::http::StatusCode::UNAUTHORIZED,
            Some("application/json"),
            r#"{"error":"invalid token","token":"secret-token-leak"}"#,
            "UNAUTHORIZED",
            "json",
            false,
        ),
    ] {
        let route = Router::new().route(
            "/api/v1/fs/directories",
            get(move |headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                let mut resp = (status_code, body).into_response();
                if let Some(ct) = content_type_header {
                    resp.headers_mut()
                        .insert(axum::http::header::CONTENT_TYPE, ct.parse().unwrap());
                } else {
                    resp.headers_mut().remove(axum::http::header::CONTENT_TYPE);
                }
                resp
            }),
        );
        let (root, service, host, task) = fixture(route).await;
        let error = MachineClient::new()
            .execute(
                &service,
                request(
                    &host,
                    Operation::Directories {
                        path: Some("/space".into()),
                        include_hidden: false,
                    },
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, expected_code);
        let machine_err = error
            .machine_error
            .as_ref()
            .expect("machine error must be present");
        assert_eq!(machine_err.retryable, retryable);
        assert_eq!(
            machine_err
                .details
                .get("httpStatus")
                .and_then(|v| v.as_u64()),
            Some(status_code.as_u16() as u64)
        );
        assert_eq!(
            machine_err
                .details
                .get("contentTypeClass")
                .and_then(|v| v.as_str()),
            Some(expected_class)
        );
        let debug_str = format!("{error:?}");
        assert!(!debug_str.contains("secret-token-leak"));
        assert!(!debug_str.contains("plain 404 from proxy"));
        assert!(!debug_str.contains("not found without content-type"));
        assert!(!debug_str.contains("<html>"));
        cleanup(root, task).await;
    }

    // Verify existing valid ErrorEnvelope is preserved with application/json
    let req_id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4";
    let valid_envelope_body = format!(
        r#"{{"error":{{"code":"DIRECTORY_NOT_FOUND","message":"Not found.","retryable":false,"requestId":"{req_id}","details":{{}}}}}}"#
    );
    let route = Router::new().route(
        "/api/v1/fs/directories",
        get(move |headers: axum::http::HeaderMap| {
            let body = valid_envelope_body.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                (
                    axum::http::StatusCode::NOT_FOUND,
                    [("content-type", "application/json")],
                    body,
                )
                    .into_response()
            }
        }),
    );
    let (root, service, host, task) = fixture(route).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::Directories {
                    path: Some("/space".into()),
                    include_hidden: false,
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "DIRECTORY_NOT_FOUND");
    assert_eq!(error.request_id.as_deref(), Some(req_id));
    cleanup(root, task).await;
}
#[tokio::test]
async fn generation_cancels_blocked_http_without_release() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let route = Router::new().route(
        "/api/v1/fs/directories",
        get(move || {
            let tx = tx.clone();
            async move {
                tx.send(()).await.unwrap();
                std::future::pending::<String>().await
            }
        }),
    );
    let (root, service, host, task) = fixture(route).await;
    let client = MachineClient::new();
    let pending = client.execute(
        &service,
        request(
            &host,
            Operation::Directories {
                path: None,
                include_hidden: false,
            },
        ),
    );
    let change = async {
        rx.recv().await.unwrap();
        service
            .forget(host.host_id.clone(), host.generation)
            .await
            .unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(pending, change)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap_err().code, "PAIRED_HOST_STALE_GENERATION");
    cleanup(root, task).await;
}
#[tokio::test]
async fn ambiguous_journal_never_repeats_mutation() {
    let id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4";
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = sent.clone();
    let route = Router::new()
        .route(
            "/api/v1/workspace/operations/{id}",
            get(move || async move { Json(json!({"state":"pending","requestId":id})) }),
        )
        .route(
            "/api/v1/workspace/projects",
            post(move || {
                let sent = sent.clone();
                async move {
                    sent.store(true, std::sync::atomic::Ordering::SeqCst);
                    "unexpected mutation"
                }
            }),
        );
    let (root, service, host, task) = fixture(route).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::RegisterProject {
                    request: m::RegisterRequest {
                        request_id: id.into(),
                        repo_path: "/same".into(),
                    },
                },
            ),
        )
        .await
        .unwrap_err();
    assert!(error.ambiguous);
    assert_eq!(error.request_id.as_deref(), Some(id));
    assert!(!observed.load(std::sync::atomic::Ordering::SeqCst));
    cleanup(root, task).await;
}
#[tokio::test]
async fn pending_mutation_response_retains_request_and_ambiguity() {
    let id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4";
    let route=Router::new().route("/api/v1/workspace/operations/{id}",get(move ||async move {(axum::http::StatusCode::NOT_FOUND,Json(json!({"error":{"code":"OPERATION_NOT_FOUND","message":"missing","retryable":false,"requestId":id,"details":{}}})))})).route("/api/v1/workspace/projects",post(move ||async move {(axum::http::StatusCode::ACCEPTED,Json(json!({"state":"pending","requestId":id})))}));
    let (root, service, host, task) = fixture(route).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::RegisterProject {
                    request: m::RegisterRequest {
                        request_id: id.into(),
                        repo_path: "/same".into(),
                    },
                },
            ),
        )
        .await
        .unwrap_err();
    cleanup(root, task).await;
    assert!(
        error.ambiguous,
        "pending response must not lose its mutation identity: {error:?}"
    );
    assert_eq!(error.request_id.as_deref(), Some(id));
}
#[tokio::test]
async fn wrong_authenticated_machine_cannot_be_adopted() {
    let wrong = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (root, service, host, task) = fixture_identity(Router::new(), wrong.clone()).await;
    wrong.store(true, std::sync::atomic::Ordering::SeqCst);
    let error = MachineClient::new()
        .execute(&service, request(&host, Operation::Capabilities))
        .await
        .unwrap_err();
    assert_eq!(error.code, "PAIRED_HOST_WRONG_MACHINE");
    cleanup(root, task).await;
}
#[tokio::test]
async fn capability_absence_fails_closed() {
    let (root, service, host, task) = fixture(Router::new()).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::Worktrees {
                    workspace_id: "same".into(),
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "PAIRED_HOST_CAPABILITY_UNAVAILABLE");
    cleanup(root, task).await;
}

/// D21: a host that does not advertise supervisorBotsV1 (every host before it) never receives a
/// fence of a bot other than `default`: the send and the fence push are refused with
/// SUPERVISOR_PEER_TOO_OLD before anything is sent.
#[tokio::test]
async fn another_bots_fence_to_a_host_without_bots_is_refused_peer_too_old() {
    let (root, service, host, task) = fixture(Router::new()).await;
    let work =
        || ferryx_agent_control_proto::fence::SupervisorFence::new("user-1", 2).for_bot("work");
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::AgentControl {
                    op: ferryx_agent_control_proto::AgentControlOp::Send {
                        session_id: "s-1".into(),
                        text: "hi".into(),
                        request_id: Some("work-send".into()),
                        expected_conversation_id: None,
                    },
                    fence: Some(work()),
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.code,
        ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
    );
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::SupervisorFence {
                    account: "user-1".into(),
                    fence: 2,
                    supervisor_id: Some("work".into()),
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.code,
        ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
    );
    cleanup(root, task).await;
}

/// D8/D20: a non-default bot memory exchange never goes to a peer without `supervisorBotsV1`.
/// When the pairing itself lacks an attach key, the E2E-only guard refuses first with
/// `REPAIR_REQUIRED`; once E2E-paired, a peer without `supervisorBotsV1` (even when it advertises
/// `supervisorMemorySyncV1`) is refused `SUPERVISOR_PEER_TOO_OLD` before anything is sent.
#[tokio::test]
async fn another_bots_memory_sync_to_a_host_without_bots_is_refused_peer_too_old() {
    use base64::Engine as _;

    let default_route = Operation::SupervisorPeerMemorySync {
        exchange: json!({ "fromMachineId": "mach-a", "pushed": [], "pullSince": 0 }),
    }
    .route()
    .unwrap();
    assert_eq!(default_route.bots_capability, None);

    let work_route = Operation::SupervisorPeerMemorySync {
        exchange: json!({
            "fromMachineId": "mach-a",
            "pushed": [],
            "pullSince": 0,
            "supervisorId": "work"
        }),
    }
    .route()
    .unwrap();
    assert_eq!(work_route.bots_capability, Some("supervisorBotsV1"));

    // Unattached legacy pairing refuses before probing capabilities (E2E-only invariant).
    let unattached_root =
        ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
            .await
            .unwrap();
    let unattached_dir = unattached_root.path().join("data");
    let unattached_host = {
        let data_dir = unattached_dir.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let mut store =
                super::super::inventory::Inventory::open_test_loopback(&data_dir).unwrap();
            let view = store
                .pair(&super::super::inventory::Pairing {
                    relay_origin: "https://relay.example".into(),
                    machine_id: "a".into(),
                    display_label: "legacy".into(),
                    grant_scope: GrantScope::Machine,
                    device_token: "fixture-secret".into(),
                })
                .unwrap();
            Ok(view)
        })
        .await
        .unwrap()
    };
    let unattached_service = PairedHostService::open_test_loopback(unattached_dir);
    let error = MachineClient::new()
        .execute(
            &unattached_service,
            request(
                &unattached_host,
                Operation::SupervisorPeerMemorySync {
                    exchange: json!({
                        "fromMachineId": "mach-a",
                        "pushed": [],
                        "pullSince": 0,
                        "supervisorId": "work"
                    }),
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "REPAIR_REQUIRED");
    ferryx_foundation::blocking::run_blocking(move || {
        unattached_root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();

    // E2E-attached pairing without `supervisorBotsV1` refuses with `SUPERVISOR_PEER_TOO_OLD`.
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = service
        .test_pair_attached(
            super::super::inventory::Pairing {
                relay_origin: "https://relay.example".into(),
                machine_id: "a".into(),
                display_label: "fixture".into(),
                grant_scope: GrantScope::Machine,
                device_token: "fixture-secret".into(),
            },
            super::super::inventory::HostAttach {
                machine_attach_public_key: base64::engine::general_purpose::STANDARD
                    .encode([7u8; 32]),
                enrollment_epoch: "1".into(),
            },
        )
        .await
        .unwrap();
    store_cached_capabilities(
        capabilities_cache_key(&host),
        m::Capabilities {
            api_version: 1,
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            platform: m::Platform::Linux,
            access_scope: m::AccessScope::Machine,
            permission: m::Permission::Control,
            capabilities: vec![
                ferryx_daemon_client::remote::server::supervisor_api::SUPERVISOR_MEMORY_SYNC_CAPABILITY.into(),
            ],
            limits: m::Limits {
                directory_entries: 1000,
                terminal_sessions: 64,
            },
            schema_fingerprint: None,
            schema_major: None,
            published_origins: Vec::new(),
            reference_host_id: None,
        },
    );
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::SupervisorPeerMemorySync {
                    exchange: json!({
                        "fromMachineId": "mach-a",
                        "pushed": [],
                        "pullSince": 0,
                        "supervisorId": "work"
                    }),
                },
            ),
        )
        .await
        .unwrap_err();
    evict_capabilities_for_host(&host.host_id, host.generation);
    assert_eq!(
        error.code,
        ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
    );
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn peer_memory_sync_route_refuses_bad_ids_and_default_runs_without_bots() {
    use base64::Engine as _;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let overlong = "a".repeat(ferryx_hub_proto::supervisor_home::MAX_SUPERVISOR_ID_LEN + 1);
    for bad in [
        json!(null),
        json!(123),
        json!(true),
        json!(["work"]),
        json!("../escape"),
        json!(overlong),
    ] {
        let route = Operation::SupervisorPeerMemorySync {
            exchange: json!({
                "fromMachineId": "mach-a",
                "pushed": [],
                "pullSince": 0,
                "supervisorId": bad,
            }),
        }
        .route();
        let Some(err) = route.err() else {
            panic!("supervisorId={bad} was routed");
        };
        assert_eq!(
            err.code, "INVALID_REQUEST",
            "must reject supervisorId={bad}"
        );
    }

    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let alloc_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_route = Arc::clone(&alloc_hits);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/api/v1/attach/session",
        post(move || {
            let hits_for_route = Arc::clone(&hits_for_route);
            async move {
                hits_for_route.fetch_add(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "code": "TEST_E2E_REACHED", "message": "reached" } })),
                )
            }
        }),
    );
    let server_task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = service
        .test_pair_attached(
            super::super::inventory::Pairing {
                relay_origin: origin,
                machine_id: "a".into(),
                display_label: "fixture".into(),
                grant_scope: GrantScope::Machine,
                device_token: "fixture-secret".into(),
            },
            super::super::inventory::HostAttach {
                machine_attach_public_key: base64::engine::general_purpose::STANDARD
                    .encode([7u8; 32]),
                enrollment_epoch: "1".into(),
            },
        )
        .await
        .unwrap();
    store_cached_capabilities(
        capabilities_cache_key(&host),
        m::Capabilities {
            api_version: 1,
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            platform: m::Platform::Linux,
            access_scope: m::AccessScope::Machine,
            permission: m::Permission::Control,
            capabilities: vec![
                ferryx_daemon_client::remote::server::supervisor_api::SUPERVISOR_MEMORY_SYNC_CAPABILITY.into(),
            ],
            limits: m::Limits {
                directory_entries: 1000,
                terminal_sessions: 64,
            },
            schema_fingerprint: None,
            schema_major: None,
            published_origins: Vec::new(),
            reference_host_id: None,
        },
    );

    // Non-default bot still fails closed before touching E2E transport.
    let work_err = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::SupervisorPeerMemorySync {
                    exchange: json!({
                        "fromMachineId": "mach-a",
                        "pushed": [],
                        "pullSince": 0,
                        "supervisorId": "work"
                    }),
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        work_err.code,
        ferryx_agent_control_proto::fence::SUPERVISOR_PEER_TOO_OLD
    );
    assert_eq!(alloc_hits.load(Ordering::SeqCst), 0);

    // Invalid supervisorId also fails locally before touching E2E transport.
    let null_err = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::SupervisorPeerMemorySync {
                    exchange: json!({
                        "fromMachineId": "mach-a",
                        "pushed": [],
                        "pullSince": 0,
                        "supervisorId": null
                    }),
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(null_err.code, "INVALID_REQUEST");
    assert_eq!(alloc_hits.load(Ordering::SeqCst), 0);

    // Absent supervisorId and explicit "default" both pass MachineClient::execute capability
    // routing and reach the peer without `supervisorBotsV1`.
    // The POSTs are session allocations, not deliveries: the refused mux dial falls back to the
    // legacy tunnel (`secure_http::shared_request`), which allocates again, and neither writes
    // the exchange. So assert that each id reaches the transport, not how often it allocates.
    for payload in [
        json!({ "fromMachineId": "mach-a", "pushed": [], "pullSince": 0 }),
        json!({
            "fromMachineId": "mach-a",
            "pushed": [],
            "pullSince": 0,
            "supervisorId": "default"
        }),
    ] {
        let before = alloc_hits.load(Ordering::SeqCst);
        let err = MachineClient::new()
            .execute(
                &service,
                request(
                    &host,
                    Operation::SupervisorPeerMemorySync { exchange: payload },
                ),
            )
            .await
            .unwrap_err();
        // The fixture's 400 to the allocation, so the request got past every local refusal.
        assert_eq!(err.code, "E2E_UNSUPPORTED");
        assert!(alloc_hits.load(Ordering::SeqCst) > before);
    }

    evict_capabilities_for_host(&host.host_id, host.generation);
    server_task.abort();
    let _ = server_task.await;
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn response_provenance_is_fenced_over_http() {
    let id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4";
    let wt = json!({"wsId":"wanted","slug":"branch"});
    let worktree = json!({"workspaceId":"wanted","identity":wt,"path":"/repo/branch","head":"abc","branch":null,"bare":false,"detached":false,"locked":null,"prunable":null,"managed":true});
    let session = json!({"target":{"machineId":"a","daemonEpoch":"7","sessionId":"s"},"workspaceId":"wanted","worktree":wt,"cwd":"/repo","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"0","endSequence":"0"});
    let mut cases = vec![];
    for field in ["workspaceId", "identity"] {
        let mut bad = worktree.clone();
        bad[field] = if field == "identity" {
            json!({"wsId":"wrong","slug":"branch"})
        } else {
            json!("wrong")
        };
        cases.push((
            json!({"kind":"worktrees","workspaceId":"wanted"}),
            json!({"revision":"1","worktrees":[bad.clone()]}),
            "/workspace/worktrees",
        ));
        cases.push((json!({"kind":"createWorktree","request":{"requestId":id,"workspaceId":"wanted","worktree":wt}}), bad, "/workspace/worktrees"));
    }
    let status = json!({"workspaceId":"wanted","worktree":wt,"dirty":{"isDirty":false,"files":[]},"dirtyCount":0,"branchDeletion":null,"locked":null,"prunable":null,"liveSessionIds":[],"revision":"1"});
    for field in ["workspaceId", "worktree"] {
        let mut bad = status.clone();
        bad[field] = if field == "worktree" {
            json!({"wsId":"wanted","slug":"wrong"})
        } else {
            json!("wrong")
        };
        cases.push((
            json!({"kind":"worktreeStatus","workspaceId":"wanted","worktree":wt}),
            bad,
            "/workspace/worktrees/status",
        ));
    }
    for field in ["workspaceId", "worktree", "target"] {
        let mut bad = session.clone();
        bad[field] = match field {
            "worktree" => json!({"wsId":"wanted","slug":"wrong"}),
            "target" => json!({"machineId":"wrong","daemonEpoch":"7","sessionId":"s"}),
            _ => json!("wrong"),
        };
        cases.push((json!({"kind":"createSession","request":{"requestId":id,"workspaceId":"wanted","worktree":wt,"cols":80,"rows":24,"inheritFromSessionId":null,"cwdRelative":null,"startup":{"kind":"shell"}}}),bad.clone(),"/sessions"));
        if field != "worktree" {
            cases.push((json!({"kind":"sessions","workspaceId":"wanted"}),json!({"revision":"1","completeness":"complete","sessions":[bad.clone()],"unavailableWorkspaceIds":[]}),"/sessions"));
        }
        if field == "target" {
            cases.push((json!({"kind":"operation","requestId":id}),json!({"state":"completed","requestId":id,"outcome":{"kind":"session","session":bad}}),"/workspace/operations/3941b9de-b16d-4d9a-ae0a-118f90fd91f4"));
        }
    }
    let mut adopted = vec![];
    for (op, body, path) in cases {
        let operation: Operation = serde_json::from_value(op.clone()).unwrap();
        let route = Router::new().route(
            &format!("/api/v1{path}"),
            get({
                let body = body.clone();
                move || {
                    let body = body.clone();
                    async move { Json(body) }
                }
            })
            .post(move || {
                let body = body.clone();
                async move { Json(body) }
            }),
        );
        let (root, service, host, task) = provenance_fixture(route).await;
        let result = MachineClient::new()
            .execute(&service, request(&host, operation))
            .await;
        if result.is_ok() {
            adopted.push(op);
        }
        cleanup(root, task).await;
    }
    assert!(adopted.is_empty(), "wrong provenance adopted: {adopted:?}");
}
async fn provenance_fixture(
    extra: Router,
) -> (tempfile::TempDir, PairedHostService, HostView, MockE2eRelay) {
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let gateway = Router::new()
        .route("/api/v1/capabilities",get(|| async { let mut c=caps("a"); c["capabilities"]=json!(["machineWorkspaceV1","managedWorktreesV1","terminalCreateV1","futureAdditiveV2"]);Json(c)}))
        .merge(extra).fallback(|| async { (axum::http::StatusCode::NOT_FOUND, Json(json!({"error":{"code":"OPERATION_NOT_FOUND","message":"missing","retryable":false,"requestId":"3941b9de-b16d-4d9a-ae0a-118f90fd91f4","details":{}}}))) });
    let relay = MockE2eRelay::spawn("a", gateway).await;
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    (root, service, host, relay)
}

#[tokio::test]
async fn predecessor_epoch_and_additive_capabilities_are_preserved() {
    let row = json!({"target":{"machineId":"a","daemonEpoch":"7","sessionId":"s"},"workspaceId":"wanted","worktree":null,"cwd":"/repo","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"0","endSequence":"0"});
    let route=Router::new().route("/api/v1/sessions",get(move || {let row=row.clone();async move {Json(json!({"revision":"1","completeness":"complete","sessions":[row],"unavailableWorkspaceIds":[]}))}}));
    let (root, service, host, task) = provenance_fixture(route).await;
    let result = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::Sessions {
                    workspace_id: Some("wanted".into()),
                },
            ),
        )
        .await;
    cleanup(root, task).await;
    let OperationResult::Sessions(rows) = result.unwrap().result else {
        panic!("sessions")
    };
    assert_eq!(rows.sessions[0].target.daemon_epoch, Epoch(7));
}
#[tokio::test]
async fn a_session_asked_for_at_epoch_zero_answers_with_its_own_epoch() {
    let row = json!({"status":"exited","exit":{"code":0,"signal":null},"session":{"target":{"machineId":"a","daemonEpoch":"7","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/repo","cols":80,"rows":24,"running":false,"providerSession":null,"startSequence":"0","endSequence":"0"}});
    let route = Router::new().route(
        "/api/v1/sessions/s",
        get(move || {
            let row = row.clone();
            async move { Json(row) }
        }),
    );
    let (root, service, host, task) = provenance_fixture(route).await;
    let client = MachineClient::new();
    let ask = |daemon_epoch| {
        client.execute(
            &service,
            request(
                &host,
                Operation::Session {
                    session_id: "s".into(),
                    daemon_epoch,
                },
            ),
        )
    };
    let unnamed = ask(Epoch(0)).await;
    let other = ask(Epoch(8)).await;
    cleanup(root, task).await;
    assert!(matches!(
        unnamed.unwrap().result,
        OperationResult::Session(m::SessionDetail::Exited { session, .. })
            if session.target.daemon_epoch == Epoch(7)
    ));
    assert_eq!(other.unwrap_err().code, "PAIRED_HOST_WRONG_MACHINE");
}
#[tokio::test]
async fn gatefix_remote_error_never_projects_bearer_text() {
    for code in ["WORKTREE_REMOVED_BRANCH_RETAINED", "fixture-secret"] {
        let route = Router::new().route("/api/v1/fs/directories", get(move |headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer fixture-secret");
            (axum::http::StatusCode::CONFLICT, Json(json!({"error": {
                "code": code, "message": "Bearer fixture-secret", "retryable": false,
                "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
                "details": {"branch": "fixture-secret", "nested": {"token": "fixture-secret"},
                    "fixture-secret": true, "pruned": "fixture-secret", "worktreeRemoved": true, "branchDeleted": false}
            }})))
        }));
        let (root, service, host, task) = fixture(route).await;
        let error = MachineClient::new()
            .execute(
                &service,
                request(
                    &host,
                    Operation::Directories {
                        path: None,
                        include_hidden: false,
                    },
                ),
            )
            .await
            .unwrap_err();
        cleanup(root, task).await;
        let wire = serde_json::to_string(&error).unwrap();
        assert!(
            !wire.contains("fixture-secret"),
            "native error leaked fixture bearer: {wire}"
        );
        assert!(!format!("{error:?}").contains("fixture-secret"));
        let projected = error.machine_error.unwrap();
        if code == "WORKTREE_REMOVED_BRANCH_RETAINED" {
            assert_eq!(error.code, code);
            assert_eq!(
                serde_json::to_value(projected.details).unwrap(),
                json!({"worktreeRemoved": true, "branchDeleted": false})
            );
        } else {
            assert_eq!(error.code, "PAIRED_HOST_REMOTE_ERROR");
            assert!(projected.details.is_empty());
        }
    }
}

/// F4 MINOR-1: the agent-control access refusal keeps its fixed marker through the safe
/// projection (a standby keys its grant repair on it); a plain FORBIDDEN, or another detail
/// value, carries none.
#[test]
fn the_agent_control_refusal_marker_survives_the_projection() {
    let error = |code: &str, details: serde_json::Value| m::MachineError {
        code: code.into(),
        message: "Bearer fixture-secret".into(),
        retryable: false,
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        details: details.as_object().cloned().unwrap_or_default(),
    };
    let marked = project_remote_error(error(
        "FORBIDDEN",
        json!({"refusal": "agentControl", "secret": "fixture-secret"}),
    ));
    assert_eq!(
        serde_json::to_value(&marked.details).unwrap(),
        json!({"refusal": "agentControl"})
    );
    assert!(ferryx_agent_control_proto::policy::is_agent_control_refusal(&marked.details));
    let plain = project_remote_error(error("FORBIDDEN", json!({})));
    assert!(plain.details.is_empty());
    let other = project_remote_error(error("FORBIDDEN", json!({"refusal": "fixture-secret"})));
    assert!(other.details.is_empty());
    let not_forbidden =
        project_remote_error(error("NOT_FOUND", json!({"refusal": "agentControl"})));
    assert!(not_forbidden.details.is_empty());
}

#[test]
fn a_remote_desktop_input_failure_keeps_its_known_reason_and_applied_count_only() {
    let project = |code: &str, details: serde_json::Value| {
        let error = project_remote_error(m::MachineError {
            code: code.into(),
            message: "Bearer fixture-secret".into(),
            retryable: false,
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            details: details.as_object().cloned().unwrap_or_default(),
        });
        serde_json::to_value(error.details).unwrap()
    };
    // The remote's own steps never pass; this build writes them from the reason.
    let remote = json!({
        "reason": "backend_error",
        "next": ["run fixture-secret"],
        "applied": 4,
        "secret": "fixture-secret",
    });
    assert_eq!(
        project("RD_INPUT_FAILED", remote.clone()),
        json!({
            "reason": "backend_error",
            "next": ["rd_release_all", "rd_get_screen_info"],
            "applied": 4,
        })
    );
    assert_eq!(project("RD_NO_FRAME", remote.clone()), json!({}));
    assert_eq!(project("INVALID_REQUEST", remote), json!({}));
    assert_eq!(
        project(
            "INVALID_REQUEST",
            json!({"reason": "empty_hotkey", "next": ["run fixture-secret"], "applied": 2})
        ),
        json!({
            "reason": "empty_hotkey",
            "next": [r#"rd_hotkey {"keys":["Ctrl","A"]}"#],
            "applied": 2,
        })
    );
    // An unknown reason is dropped with its steps; the count stands on its own.
    for reason in [json!("fixture-secret"), json!("Timeout"), json!(7)] {
        assert_eq!(
            project(
                "RD_INPUT_FAILED",
                json!({"reason": reason, "next": ["run fixture-secret"], "applied": 4})
            ),
            json!({"applied": 4})
        );
    }
    for applied in [json!(-1), json!(1.5), json!("4"), json!((1u64 << 20) + 1)] {
        assert_eq!(
            project("RD_INPUT_FAILED", json!({"applied": applied})),
            json!({})
        );
    }
}

#[test]
fn a_replacement_session_id_survives_the_projection_only_on_not_found() {
    let project = |code: &str, replacement: serde_json::Value| {
        project_remote_error(m::MachineError {
            code: code.into(),
            message: "Bearer fixture-secret".into(),
            retryable: false,
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            details: json!({"replacementSessionId": replacement, "secret": "fixture-secret"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        })
    };
    assert_eq!(
        serde_json::to_value(project("SESSION_NOT_FOUND", json!("new-session")).details).unwrap(),
        json!({"replacementSessionId": "new-session"})
    );
    for malformed in [json!(""), json!(7), json!("../etc"), json!("a".repeat(129))] {
        assert!(project("SESSION_NOT_FOUND", malformed).details.is_empty());
    }
    assert!(project("NOT_FOUND", json!("new-session"))
        .details
        .is_empty());
    assert_eq!(
        project("PANE_NOT_RESTORABLE", json!("new-session")).code,
        "PANE_NOT_RESTORABLE"
    );
}

#[test]
fn a_recorded_pane_end_survives_the_projection_only_on_not_found() {
    let project = |code: &str, end: serde_json::Value| {
        project_remote_error(m::MachineError {
            code: code.into(),
            message: "Bearer fixture-secret".into(),
            retryable: false,
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            details: json!({"paneEnded": end, "secret": "fixture-secret"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        })
    };
    for end in ["closed", "exited"] {
        assert_eq!(
            serde_json::to_value(project("SESSION_NOT_FOUND", json!(end)).details).unwrap(),
            json!({ "paneEnded": end })
        );
    }
    for (mark, kept) in [
        (
            json!(true),
            json!({"paneEnded": "exited", "paneMayReturn": true}),
        ),
        (
            json!(false),
            json!({"paneEnded": "exited", "paneMayReturn": false}),
        ),
        (json!("fixture-secret"), json!({"paneEnded": "exited"})),
    ] {
        let error = project_remote_error(m::MachineError {
            code: "SESSION_NOT_FOUND".into(),
            message: "gone".into(),
            retryable: false,
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            details: json!({"paneEnded": "exited", "paneMayReturn": mark})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        });
        assert_eq!(serde_json::to_value(error.details).unwrap(), kept);
    }
    for malformed in [json!("fixture-secret"), json!(7), json!(null)] {
        assert!(project("SESSION_NOT_FOUND", malformed).details.is_empty());
    }
    assert!(project("NOT_FOUND", json!("closed")).details.is_empty());
}

#[test]
fn a_live_conversation_owner_survives_the_projection_only_on_a_conflict() {
    let project = |code: &str, existing: serde_json::Value| {
        project_remote_error(m::MachineError {
            code: code.into(),
            message: "Bearer fixture-secret".into(),
            retryable: false,
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            details: json!({"existingSessionId": existing, "secret": "fixture-secret"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        })
    };
    assert_eq!(
        serde_json::to_value(project("AGENT_SESSION_CONFLICT", json!("live-session")).details)
            .unwrap(),
        json!({"existingSessionId": "live-session"})
    );
    assert!(project("AGENT_SESSION_CONFLICT", json!("../etc"))
        .details
        .is_empty());
    assert!(project("SESSION_NOT_FOUND", json!("live-session"))
        .details
        .is_empty());
}

#[test]
fn a_surviving_agent_is_named_to_the_paired_client() {
    let project = |code: &str| {
        project_remote_error(m::MachineError {
            code: code.into(),
            message: "Bearer fixture-secret".into(),
            retryable: false,
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            details: json!({
                "existingSessionId": "live-session",
                "survivorPid": 4242,
                "survivorCommand": "claude\u{1b} --resume",
                "secret": "fixture-secret",
            })
            .as_object()
            .cloned()
            .unwrap(),
        })
    };
    assert_eq!(
        serde_json::to_value(project("AGENT_SESSION_CONFLICT").details).unwrap(),
        json!({
            "existingSessionId": "live-session",
            "survivorPid": 4242,
            "survivorCommand": "claude --resume",
        })
    );
    assert_eq!(
        serde_json::to_value(project("PANE_NOT_RESTORABLE").details).unwrap(),
        json!({"survivorPid": 4242, "survivorCommand": "claude --resume"})
    );
    assert!(project("SESSION_NOT_FOUND").details.is_empty());
}

/// A holder's typed supervisor refusal reaches the standby as its code; a standby refusal keeps
/// only the holder it names. A code outside the supervisor contract stays generic.
#[test]
fn supervisor_refusal_codes_survive_the_projection() {
    let error = |code: &str, details: serde_json::Value| m::MachineError {
        code: code.into(),
        message: "Bearer fixture-secret".into(),
        retryable: false,
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        details: details.as_object().cloned().unwrap_or_default(),
    };
    let standby = project_remote_error(error(
        "SUPERVISOR_STANDBY",
        json!({"holderMachineId": "mach-c", "holderLabel": "Laptop C", "secret": "fixture-secret"}),
    ));
    assert_eq!(standby.code, "SUPERVISOR_STANDBY");
    assert_eq!(
        serde_json::to_value(&standby.details).unwrap(),
        json!({"holderMachineId": "mach-c", "holderLabel": "Laptop C"})
    );
    // INVALID_STATE is no SUPERVISOR_* code: the holder's lane pause and setup refusals carry it.
    for code in [
        "REMOTE_HOST_UNMAPPED",
        "REVISION_CONFLICT",
        "SUPERVISOR_OWNED",
        "INVENTORY_INCOMPLETE",
        "SUPERVISOR_PROJECT_UNKNOWN",
        "INVALID_STATE",
    ] {
        let projected = project_remote_error(error(code, json!({"secret": "fixture-secret"})));
        assert_eq!(projected.code, code);
        assert!(projected.details.is_empty(), "{code}");
    }
    assert_eq!(
        project_remote_error(error("STORAGE", json!({}))).code,
        "PAIRED_HOST_REMOTE_ERROR"
    );
    // A prefix code passes only in the wire shape.
    assert_eq!(
        project_remote_error(error("MHC_DOWN", json!({}))).code,
        "MHC_DOWN"
    );
    let long = format!("MEMORY_{}", "X".repeat(64));
    for code in [
        "MHC_ bearer fixture-secret",
        "MEMORY_x",
        "MHC_\nX",
        long.as_str(),
    ] {
        assert_eq!(
            project_remote_error(error(code, json!({}))).code,
            "PAIRED_HOST_REMOTE_ERROR",
            "{code:?}"
        );
    }
}

#[tokio::test]
async fn gatefix_journal_error_uses_the_same_safe_projection() {
    let id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4";
    let route = Router::new().route("/api/v1/workspace/operations/{id}", get(move || async move {
        Json(json!({"state":"completed", "requestId":id, "outcome":{"kind":"error", "error":{
            "code":"WORKTREE_REMOVED_PRUNE_FAILED", "message":"fixture-secret", "retryable":false,
            "requestId":id, "details":{"branch":"fixture-secret", "pruned":false, "worktreeRemoved":true}
        }}}))
    }));
    let (root, service, host, task) = fixture(route).await;
    let result = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::Operation {
                    request_id: id.into(),
                },
            ),
        )
        .await
        .unwrap();
    cleanup(root, task).await;
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("fixture-secret"));
    let OperationResult::Operation(m::Operation::Completed { outcome, .. }) = result.result else {
        panic!("journal error");
    };
    let m::OperationOutcome::Error { error } = *outcome else {
        panic!("journal error outcome");
    };
    assert_eq!(
        serde_json::to_value(error.details).unwrap(),
        json!({"pruned":false, "worktreeRemoved":true})
    );
}

#[tokio::test]
async fn gatefix_create_only_peer_receives_zero_socket_requests() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let route = Router::new()
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"0","endSequence":"0"}})) }))
        .route("/api/v1/terminal/s", get(move || { let attempts = attempts.clone(); async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            axum::http::StatusCode::FORBIDDEN
        }}));
    // This fixture advertises terminalCreateV1 but not terminalStreamV1.
    let (root, service, host, task) = provenance_fixture(route).await;
    let descriptor = crate::terminal_transport::Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let result = MachineClient::new()
        .attach_terminal(&service, &descriptor, false)
        .await;
    cleanup(root, task).await;
    assert_eq!(
        observed.load(Ordering::SeqCst),
        0,
        "create-only peer received a socket request"
    );
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("stream capability must be required"),
    };
    assert_eq!(error.code, "PAIRED_HOST_CAPABILITY_UNAVAILABLE");
    assert_eq!(serde_json::to_value(error).unwrap()["ambiguous"], false);
}

/// A host that refuses a pane another device controls names the holder and offers the takeover
/// only to a client that asks for the typed refusal; the flag is on the one attach that wants it.
#[tokio::test]
async fn a_control_conflict_keeps_its_holder_and_only_a_takeover_attach_says_so() {
    type Seen = Vec<(Option<String>, String)>;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Seen::new()));
    let recorded = seen.clone();
    let route = Router::new()
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"0","endSequence":"0"}})) }))
        .route("/api/v1/terminal/s", get(move |headers: axum::http::HeaderMap, axum::extract::RawQuery(query): axum::extract::RawQuery| { let recorded = recorded.clone(); async move {
            let format = headers.get("x-ferryx-refusal-format").and_then(|value| value.to_str().ok()).map(str::to_owned);
            recorded.lock().unwrap().push((format, query.unwrap_or_default()));
            (axum::http::StatusCode::CONFLICT, Json(json!({"code":"CONTROL_CONFLICT","message":"fixture-secret","details":{"holder":"Studio\n","takeover":true,"takenGeneration":4,"token":"fixture-secret"}})))
        }}));
    let (root, service, host, task) = fixture_identity_capabilities(
        route,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        vec!["terminalCreateV1", "terminalStreamV1"],
    )
    .await;
    let descriptor = crate::terminal_transport::Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let mut refusals = Vec::new();
    for takeover in [true, false] {
        refusals.push(
            MachineClient::new()
                .attach_terminal(&service, &descriptor, takeover)
                .await
                .err(),
        );
    }
    cleanup(root, task).await;
    for refusal in refusals {
        let refusal = refusal.expect("the host refuses both attaches");
        assert_eq!(refusal.code, "CONTROL_CONFLICT");
        let details = refusal.machine_error.unwrap().details;
        assert_eq!(details.get("holder"), Some(&json!("Studio")));
        assert_eq!(details.get("takeover"), Some(&json!(true)));
        assert_eq!(details.get("takenGeneration"), Some(&json!(4)));
        assert_eq!(details.get("token"), None);
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "one dial per attach");
    assert!(seen
        .iter()
        .all(|(format, _)| format.as_deref() == Some("json")));
    assert!(seen[0].1.contains("takeover=1"), "{}", seen[0].1);
    assert!(!seen[1].1.contains("takeover"), "{}", seen[1].1);
}

#[tokio::test]
async fn fresh_attach_enforces_stream_capability_and_skips_session_detail_get() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    // 1) Create-only peer (lacking terminalStreamV1) is refused before dialing WS or GET /sessions/s.
    let session_gets = Arc::new(AtomicUsize::new(0));
    let ws_attempts = Arc::new(AtomicUsize::new(0));
    let sg = session_gets.clone();
    let wa = ws_attempts.clone();
    let route = Router::new()
        .route(
            "/api/v1/sessions/s",
            get(move || {
                let sg = sg.clone();
                async move {
                    sg.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::OK
                }
            }),
        )
        .route(
            "/api/v1/terminal/s",
            get(move || {
                let wa = wa.clone();
                async move {
                    wa.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::FORBIDDEN
                }
            }),
        );
    let (root, service, host, task) = provenance_fixture(route).await;
    let descriptor = crate::terminal_transport::Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let result = MachineClient::new()
        .attach_fresh_terminal(&service, &descriptor)
        .await;
    cleanup(root, task).await;
    assert_eq!(
        session_gets.load(Ordering::SeqCst),
        0,
        "fresh attach must not send GET /api/v1/sessions/{{id}}"
    );
    assert_eq!(
        ws_attempts.load(Ordering::SeqCst),
        0,
        "create-only peer must not receive a WS dial"
    );
    let err = match result {
        Err(err) => err,
        Ok(_) => panic!("fresh attach must require terminalStreamV1"),
    };
    assert_eq!(err.code, "PAIRED_HOST_CAPABILITY_UNAVAILABLE");
}

/// A create that names a shell needs a host that reads `shell`; an older host is refused before
/// anything is sent, instead of opening its default shell.
#[test]
fn create_with_a_shell_requires_the_shell_preference_capability() {
    let create = |shell: Option<&str>| Operation::CreateSession {
        request: m::CreateSessionRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            workspace_id: "project".into(),
            worktree: None,
            worktree_path: None,
            cols: 80,
            rows: 24,
            inherit_from_session_id: None,
            cwd_relative: None,
            startup: m::Startup::Shell,
            shell: shell.map(str::to_owned),
            opener: None,
        },
    };
    assert_eq!(
        create(Some("pwsh.exe")).route().unwrap().capability,
        Some(m::SHELL_PREFERENCE_CAPABILITY)
    );
    assert_eq!(
        create(None).route().unwrap().capability,
        Some("terminalCreateV1")
    );
    let mut named = create(None);
    let Operation::CreateSession { request } = &mut named else {
        unreachable!("a create")
    };
    request.opener = Some(m::SessionOpener::Viewer);
    assert_eq!(serde_json::to_value(&*request).unwrap()["opener"], "viewer");
    assert_eq!(
        named.route().unwrap().capability,
        Some(m::SESSION_OPENER_CAPABILITY)
    );
}

#[test]
fn operation_requires_machine_workspace_capability() {
    let operation = Operation::Operation {
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
    };
    assert_eq!(
        operation.route().unwrap().capability,
        Some("machineWorkspaceV1")
    );
}

#[test]
fn resources_is_an_idempotent_read_gated_on_its_capability() {
    let operation: Operation =
        serde_json::from_value(serde_json::json!({"kind": "resources"})).unwrap();
    assert!(matches!(operation, Operation::Resources));
    assert!(!operation.is_mutation());
    let route = operation.route().expect("route succeeds");
    assert_eq!(route.capability, Some("resourceUsageV1"));
    assert_eq!(route.segments, vec!["resources"]);
    assert_eq!(route.method, Method::GET);
    assert_eq!(route.request_id, None);
    assert!(route.idempotent);
    assert!(route.body.is_none());
}

#[test]
fn paste_upload_chunk_requires_machine_workspace_capability() {
    let operation = Operation::PasteUploadChunk {
        request: m::PasteUploadChunkRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            upload_id: "test-upload-1".into(),
            file_name: "test.png".into(),
            chunk_index: 0,
            total_chunks: 1,
            data: "aGVsbG8=".into(),
            offset: None,
            total_bytes: None,
        },
    };
    let route = operation.route().expect("route succeeds");
    assert_eq!(route.capability, Some("machineWorkspaceV1"));
    assert_eq!(route.segments, vec!["workspace", "paste-upload"]);
}

#[test]
fn file_read_routes_to_its_own_capability_without_journal() {
    let operation = Operation::FileRead {
        request: m::FileReadRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            session_id: Some("s".into()),
            cwd: None,
            path: "shot.png".into(),
            offset: 0,
            length: m::FILE_READ_CHUNK_MAX_BYTES,
            copy: false,
            stream: false,
        },
    };
    assert!(!operation.is_mutation());
    let route = operation.route().expect("route succeeds");
    assert_eq!(route.capability, Some("pairedFileReadV1"));
    assert_eq!(route.segments, vec!["workspace", "file-read"]);
    assert_eq!(route.method, Method::POST);
    // Idempotent read: no journal pre-query and no ambiguity relabel.
    assert_eq!(route.request_id, None);
    assert_eq!(route.response_limit, m::FILE_READ_JSON_MAX_BYTES);
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["path"], "shot.png");
    assert_eq!(body["sessionId"], "s");
    assert!(
        m::FILE_READ_JSON_MAX_BYTES > (m::FILE_READ_CHUNK_MAX_BYTES as usize / 3 + 1) * 4 + 4096
    );
    assert!(route.idempotent, "a file read may be resent over the relay");
    let mutation = Operation::RegisterProject {
        request: m::RegisterRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            repo_path: "/same".into(),
        },
    };
    assert!(!mutation.route().unwrap().idempotent);
    assert!(Operation::Capabilities.route().unwrap().idempotent);
}

#[test]
fn resources_routes_allow_multi_session_process_snapshots_past_default_json_cap() {
    let direct = Operation::Resources.route().expect("resources route");
    assert_eq!(direct.response_limit, m::RESOURCES_JSON_MAX_BYTES);
    assert!(direct.response_limit > m::MACHINE_JSON_MAX_BYTES);

    let via_agent_control = Operation::AgentControl {
        op: ferryx_agent_control_proto::AgentControlOp::HostResources(
            ferryx_agent_control_proto::HostResourcesPayload {
                request_id: "req-resources".into(),
            },
        ),
        fence: None,
    }
    .route()
    .expect("host resources agent-control route");
    assert_eq!(
        via_agent_control.response_limit,
        m::RESOURCES_JSON_MAX_BYTES
    );
}

#[test]
fn file_write_routes_to_its_own_capability_without_journal() {
    let operation = Operation::FileWrite {
        request: m::FileWriteRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            path: "/tmp/note.txt".into(),
            upload_id: "8f5c1c2a-0d3e-4b6a-9c7d-1e2f3a4b5c6d".into(),
            offset: 0,
            total_bytes: 1,
            data: "aQ==".into(),
        },
    };
    assert!(!operation.is_mutation());
    let route = operation.route().expect("route succeeds");
    assert_eq!(route.capability, Some("pairedFileWriteV1"));
    assert_eq!(route.segments, vec!["workspace", "file-write"]);
    assert_eq!(route.method, Method::POST);
    assert_eq!(route.request_id, None);
    assert!(route.idempotent);
    let body = route.body.as_ref().expect("body");
    assert!(body.len() < m::MACHINE_JSON_MAX_BYTES);
    let parsed: serde_json::Value = serde_json::from_slice(body).unwrap();
    assert_eq!(parsed["path"], "/tmp/note.txt");
}

#[test]
fn file_list_and_mkdir_route_without_a_journal() {
    let list = Operation::FileList {
        request: m::FileListRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            path: "/tmp/notes".into(),
            cursor: None,
        },
    };
    assert!(!list.is_mutation());
    let route = list.route().expect("route succeeds");
    assert_eq!(route.capability, Some("pairedFileListV1"));
    assert_eq!(route.segments, vec!["workspace", "file-list"]);
    assert!(route.idempotent);
    let mkdir = Operation::FileMkdir {
        request: m::FileMkdirRequest {
            request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
            path: "/tmp/notes".into(),
        },
    };
    let route = mkdir.route().expect("route succeeds");
    assert_eq!(route.capability, Some("pairedFileMkdirV1"));
    assert_eq!(route.segments, vec!["workspace", "file-mkdir"]);
    assert!(route.idempotent);
    assert!(route.body.as_ref().unwrap().len() < m::MACHINE_JSON_MAX_BYTES);
}

#[test]
fn copy_error_codes_survive_the_remote_error_projection() {
    for code in ["NOT_DIRECTORY", "STAGING_LOST"] {
        let body = serde_json::to_vec(&m::ErrorEnvelope {
            error: m::MachineError {
                code: code.into(),
                message: code.into(),
                retryable: false,
                request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
                details: serde_json::Map::new(),
            },
        })
        .unwrap();
        let error = map_operation_http_error(reqwest::StatusCode::BAD_REQUEST, None, None, &body);
        assert_eq!(error.code, code);
        assert_eq!(error.machine_error.unwrap().code, code);
    }
}

#[tokio::test]
async fn paste_upload_chunk_executes_and_returns_result() {
    let req_id = "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".to_string();
    let journal_id = req_id.clone();
    let route = Router::new()
        .route(
            "/api/v1/workspace/operations/{id}",
            get(move || async move {
                (
                    axum::http::StatusCode::NOT_FOUND,
                    Json(json!({
                        "error": {
                            "code": "OPERATION_NOT_FOUND",
                            "message": "missing",
                            "retryable": false,
                            "requestId": journal_id,
                            "details": {}
                        }
                    })),
                )
            }),
        )
        .route(
            "/api/v1/workspace/paste-upload",
            post(|body: axum::body::Bytes| async move {
                let req: m::PasteUploadChunkRequest =
                    m::decode_json(&body, m::MACHINE_JSON_MAX_BYTES).unwrap();
                assert_eq!(req.file_name, "test.png");
                assert_eq!(req.chunk_index, 0);
                Json(json!({
                    "remotePath": "/tmp/ferryx-paste/test.png",
                    "chunkIndex": 0
                }))
            }),
        );
    let (root, service, host, task) = fixture(route).await;
    let op = Operation::PasteUploadChunk {
        request: m::PasteUploadChunkRequest {
            request_id: req_id,
            upload_id: "u-1".into(),
            file_name: "test.png".into(),
            chunk_index: 0,
            total_chunks: 1,
            data: "aGVsbG8=".into(),
            offset: None,
            total_bytes: None,
        },
    };
    let result = MachineClient::new()
        .execute(&service, request(&host, op))
        .await;
    cleanup(root, task).await;
    let OperationResult::PasteUploadChunk(res) = result.unwrap().result else {
        panic!("expected PasteUploadChunk result");
    };
    assert_eq!(res.remote_path, Some("/tmp/ferryx-paste/test.png".into()));
    assert_eq!(res.chunk_index, 0);
}

#[tokio::test]
async fn gatefix_p06_relay_allocation_failure_surfaces_typed_error_without_ws_retry() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    for (status_code, expected_code, json_body) in [
        (
            axum::http::StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            Some(json!({
                "code": "TOKEN_REVOKED",
                "message": "Revoked credential"
            })),
        ),
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            Some(json!({
                "code": "RATE_LIMITED",
                "message": "Rate limit exceeded"
            })),
        ),
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "HOST_UNAVAILABLE",
            None,
        ),
        (
            axum::http::StatusCode::NOT_FOUND,
            "PAIRED_HOST_WRONG_MACHINE",
            Some(json!({
                "code": "MACHINE_NOT_FOUND",
                "message": "missing"
            })),
        ),
    ] {
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let ws_attempts_clone = ws_attempts.clone();
        let fail_next_alloc = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let arm_fail = fail_next_alloc.clone();
        let evict_host_id = Arc::new(std::sync::Mutex::new(None::<String>));
        let evict_host_id_cb = evict_host_id.clone();
        let gateway = Router::new()
            .route(
                "/api/v1/capabilities",
                get(|| async {
                    let mut c = caps("a");
                    c["capabilities"] =
                        json!(["machineWorkspaceV1", "terminalCreateV1", "terminalStreamV1"]);
                    Json(c)
                }),
            )
            .route(
                "/api/v1/sessions/s",
                get(move || {
                    let arm_fail = arm_fail.clone();
                    let evict_host_id_cb = evict_host_id_cb.clone();
                    async move {
                        arm_fail.store(true, Ordering::SeqCst);
                        if let Some(id) = evict_host_id_cb.lock().unwrap().as_deref() {
                            super::super::secure_http::evict_sessions(id, None);
                            super::super::relay_mux::evict_host(id);
                        }
                        Json(json!({
                            "status": "running",
                            "session": {
                                "target": { "machineId": "a", "daemonEpoch": "1", "sessionId": "s" },
                                "workspaceId": "w",
                                "worktree": null,
                                "cwd": "/fixture",
                                "cols": 80,
                                "rows": 24,
                                "running": true,
                                "providerSession": null,
                                "startSequence": "0",
                                "endSequence": "0"
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/terminal/s",
                get(move || {
                    let attempts = ws_attempts_clone.clone();
                    async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        axum::http::StatusCode::FORBIDDEN
                    }
                }),
            );

        let hook_body = json_body.clone();
        let hook: super::super::test_e2e_relay::AllocationHook = Arc::new(move |_req| {
            if fail_next_alloc.load(Ordering::SeqCst) {
                Some((status_code, hook_body.clone()))
            } else {
                None
            }
        });
        let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
            .await
            .unwrap();
        let relay = MockE2eRelay::spawn_with_allocation_hook("a", gateway, hook).await;
        let service = PairedHostService::open_test_loopback(root.path().join("data"));
        let host = relay.pair(&service).await;
        *evict_host_id.lock().unwrap() = Some(host.host_id.clone());

        let descriptor = crate::terminal_transport::Descriptor {
            host_id: host.host_id,
            generation: host.generation,
            target: m::RemoteTerminalTarget {
                machine_id: "a".into(),
                daemon_epoch: Epoch(1),
                session_id: "s".into(),
            },
            after_sequence: None,
        };

        let result = MachineClient::new()
            .attach_terminal(&service, &descriptor, false)
            .await;
        cleanup(root, relay).await;

        assert_eq!(
            ws_attempts.load(Ordering::SeqCst),
            0,
            "No WebSocket dial must be attempted when E2E session allocation fails ({expected_code})"
        );

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("allocation failure must be returned as an error"),
        };
        assert_eq!(err.code, expected_code);
    }
}

#[test]
fn test_is_relay_transport_classification() {
    assert!(is_relay_transport(
        &Url::parse("https://relay.ferryx.dev/host/m1").unwrap()
    ));
    assert!(is_relay_transport(
        &Url::parse("http://127.0.0.1:8787/host/target-id").unwrap()
    ));
    assert!(is_relay_transport(
        &Url::parse("https://custom.relay.io:8443/host/abc%20123/api/v1").unwrap()
    ));

    assert!(!is_relay_transport(
        &Url::parse("http://127.0.0.1:43821").unwrap()
    ));
    assert!(!is_relay_transport(
        &Url::parse("http://127.0.0.1:43821/").unwrap()
    ));
    assert!(!is_relay_transport(
        &Url::parse("http://192.168.1.10:43821/api/v1").unwrap()
    ));
    assert!(!is_relay_transport(
        &Url::parse("https://direct-gateway.internal:443/api/v1/terminal/s").unwrap()
    ));
}

#[test]
fn test_map_ticket_error_structured_and_plain() {
    // 1. Structured JSON ErrorEnvelope
    let body = serde_json::to_vec(&json!({
        "error": {
            "code": "UNAUTHORIZED",
            "message": "Token expired",
            "retryable": false,
            "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
            "details": { "reason": "expired" }
        }
    }))
    .unwrap();
    let err = map_ticket_error(reqwest::StatusCode::UNAUTHORIZED, &body);
    assert_eq!(err.code, "UNAUTHORIZED");
    let me = err.machine_error.unwrap();
    assert_eq!(me.details["status"], 401);
    assert_eq!(me.details["httpStatus"], 401);
    assert_eq!(
        err.request_id.as_deref(),
        Some("3941b9de-b16d-4d9a-ae0a-118f90fd91f4")
    );

    // 2. Relay simple json error
    let relay_err_body = serde_json::to_vec(&json!({
        "error": "Device token not authorized for this machine"
    }))
    .unwrap();
    let err2 = map_ticket_error(reqwest::StatusCode::UNAUTHORIZED, &relay_err_body);
    assert_eq!(err2.code, "UNAUTHORIZED");
    let me2 = err2.machine_error.unwrap();
    assert_eq!(me2.message, "Device token not authorized for this machine");
    assert_eq!(me2.details["status"], 401);
    assert_eq!(me2.details["httpStatus"], 401);
    assert!(!me2.retryable);

    // 3. Plain text / empty body 429
    let err3 = map_ticket_error(reqwest::StatusCode::TOO_MANY_REQUESTS, b"");
    assert_eq!(err3.code, "RATE_LIMITED");
    let me3 = err3.machine_error.unwrap();
    assert_eq!(me3.details["status"], 429);
    assert!(me3.retryable);

    // 4. Plain text / empty body 503
    let err4 = map_ticket_error(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        b"Service Unavailable",
    );
    assert_eq!(err4.code, "MACHINE_SERVICE_UNAVAILABLE");
    let me4 = err4.machine_error.unwrap();
    assert_eq!(me4.details["status"], 503);
    assert!(me4.retryable);

    // A 503 that names the remote desktop host keeps that reason: the machine answered.
    let unavailable = map_operation_http_error(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        None,
        None,
        br#"{"code":"RD_HOST_UNAVAILABLE","message":"no display"}"#,
    );
    assert_eq!(unavailable.code, "RD_HOST_UNAVAILABLE");

    // 5. 404 NOT_FOUND
    let err5 = map_ticket_error(reqwest::StatusCode::NOT_FOUND, b"");
    assert_eq!(err5.code, "NOT_FOUND");
    let me5 = err5.machine_error.unwrap();
    assert_eq!(me5.details["status"], 404);
    assert!(!me5.retryable);
}

#[tokio::test]
async fn test_p14_inventory_mutation_emits_inventory_changed_event() {
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let gateway = Router::new().route("/api/v1/capabilities", get(|| async { Json(caps("a")) }));
    let relay = MockE2eRelay::spawn("a", gateway).await;
    let mut service = PairedHostService::open_test_loopback(root.path().join("data"));

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    service.set_event_sink(std::sync::Arc::new(move |event| {
        let _ = tx.send(event);
    }));

    // 1. Pair mutation
    let host = relay.pair(&service).await;

    let pair_event = rx
        .try_recv()
        .expect("pair mutation must emit inventory changed event");
    assert_eq!(pair_event.r#type, "pair");
    assert_eq!(pair_event.host_id.as_deref(), Some(host.host_id.as_str()));
    assert_eq!(
        pair_event.generation.as_deref(),
        Some(host.generation.0.to_string().as_str())
    );
    let event_host = pair_event
        .host
        .as_ref()
        .expect("pair event must include host view");
    assert_eq!(event_host.host_id, host.host_id);
    assert_eq!(event_host.generation, host.generation);
    assert!(event_host.online);

    // Verify wire serialization conforms to ui/src/lib/pairedHostInventory.ts contract
    let json_val = serde_json::to_value(&pair_event).unwrap();
    assert_eq!(json_val["type"], "pair");
    assert_eq!(json_val["hostId"], host.host_id);
    assert_eq!(json_val["generation"], host.generation.0.to_string());
    assert_eq!(json_val["host"]["hostId"], host.host_id);
    assert_eq!(
        json_val["host"]["generation"],
        host.generation.0.to_string()
    );
    assert_eq!(json_val["host"]["online"], true);

    // 2. Forget mutation
    service
        .forget(host.host_id.clone(), host.generation)
        .await
        .unwrap();
    let forget_event = rx
        .try_recv()
        .expect("forget mutation must emit inventory changed event");
    assert_eq!(forget_event.r#type, "forget");
    assert_eq!(forget_event.host_id.as_deref(), Some(host.host_id.as_str()));
    assert_eq!(
        forget_event.generation.as_deref(),
        Some(host.generation.0.to_string().as_str())
    );

    cleanup(root, relay).await;
}

#[tokio::test]
async fn test_r4_n1_migrate_legacy_refuses_with_repair_required_and_emits_no_event() {
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let mut service = PairedHostService::open_test_loopback(root.path().join("data"));

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    service.set_event_sink(std::sync::Arc::new(move |event| {
        let _ = tx.send(event);
    }));

    let err = service
        .migrate_legacy(super::super::service::MigrationRequest {
            relay_origin: "http://127.0.0.1:1".into(),
            machine_id: "a".into(),
            display_label: "fixture".into(),
            device_token: Secret("fixture-secret".into()),
        })
        .await
        .unwrap_err();

    assert_eq!(err.code, "REPAIR_REQUIRED");
    assert!(
        rx.try_recv().is_err(),
        "rejected legacy migration must not emit an inventory event"
    );
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn test_r5_n3_machine_rejection_stays_definitive_and_transport_uncertainty_relabeled() {
    let mut machine = ClientError {
        code: "UNAUTHORIZED".into(),
        machine_error: Some(Box::new(m::MachineError {
            code: "UNAUTHORIZED".into(),
            message: "denied".into(),
            retryable: false,
            request_id: "srv-1".into(),
            details: Default::default(),
        })),
        request_id: None,
        ambiguous: false,
    };
    machine.relabel_transport_uncertainty("req-1");
    assert_eq!(machine.request_id.as_deref(), Some("req-1"));
    assert!(
        !machine.ambiguous,
        "a structured machine rejection is definitive"
    );

    let mut transport = ClientError {
        code: "TIMEOUT".into(),
        machine_error: None,
        request_id: None,
        ambiguous: false,
    };
    transport.relabel_transport_uncertainty("req-2");
    assert_eq!(transport.request_id.as_deref(), Some("req-2"));
    assert!(
        transport.ambiguous,
        "transport uncertainty must be relabeled ambiguous"
    );
}

#[test]
fn http_504_relay_stage_allowlist_and_forgery_rejection() {
    for (status_code, stage_header, expected_stage) in [
        (
            reqwest::StatusCode::GATEWAY_TIMEOUT,
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_DATA_PAIRING_TIMEOUT),
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_DATA_PAIRING_TIMEOUT),
        ),
        (
            reqwest::StatusCode::GATEWAY_TIMEOUT,
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT),
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT),
        ),
        (
            reqwest::StatusCode::GATEWAY_TIMEOUT,
            Some("unknown_forged_stage"),
            None,
        ),
        (
            reqwest::StatusCode::BAD_GATEWAY,
            Some(ferryx_remote_core::relay_protocol::RELAY_STAGE_UPSTREAM_TRANSFER_TIMEOUT),
            None,
        ),
    ] {
        let sanitized = stage_header.and_then(sanitize_relay_stage);
        let error = map_operation_http_error(status_code, None, sanitized, b"gateway error");
        let machine_err = error.machine_error.expect("machine error present");
        let stage = machine_err
            .details
            .get("relayStage")
            .and_then(|v| v.as_str());
        assert_eq!(stage, expected_stage);
    }
}

use super::super::direct_route::{DirectGuard, RouteState, GLOBAL_DIRECT_ROUTES};

/// Publishes `origin` as the direct adapter for `host`, as a completed negotiation would.
fn publish_direct(host: &HostView, origin: String) -> u64 {
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    let epoch = GLOBAL_DIRECT_ROUTES
        .begin_attempt(&host.host_id, std::time::Instant::now())
        .expect("fresh route admits an attempt");
    assert!(GLOBAL_DIRECT_ROUTES.publish(&host.host_id, epoch, origin, DirectGuard::default()));
    epoch
}

async fn dead_origin() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    origin
}

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (
        origin,
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    )
}

async fn fixture_direct_race(
    extra: Router,
) -> (tempfile::TempDir, PairedHostService, HostView, MockE2eRelay) {
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let gateway = Router::new()
        .route("/api/v1/capabilities", get(|| async { Json(caps("a")) }))
        .merge(extra);
    let relay =
        MockE2eRelay::spawn_with_relay_delay("a", gateway, std::time::Duration::from_millis(25))
            .await;
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    (root, service, host, relay)
}

#[tokio::test]
async fn published_direct_route_carries_machine_requests() {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let (root, service, host, task) = fixture_direct_race(Router::new()).await;
    let direct = task
        .spawn_direct(Router::new().route(
            "/api/v1/capabilities",
            get(move || {
                let hits = counted.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(caps("a"))
                }
            }),
        ))
        .await;
    let origin = direct.origin.clone();
    let epoch = publish_direct(&host, origin.clone());
    MachineClient::new()
        .execute(&service, request(&host, Operation::Capabilities))
        .await
        .unwrap();
    assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    assert_eq!(
        GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id),
        Some((origin, epoch))
    );
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    direct.shutdown().await;
    cleanup(root, task).await;
}

#[tokio::test]
async fn direct_transport_loss_falls_back_to_relay_once() {
    let (root, service, host, task) = fixture(Router::new()).await;
    publish_direct(&host, dead_origin().await);
    let mut routes = GLOBAL_DIRECT_ROUTES.subscribe();
    let response = MachineClient::new()
        .execute(&service, request(&host, Operation::Capabilities))
        .await
        .unwrap();
    assert!(matches!(response.result, OperationResult::Capabilities(_)));
    // The relay may answer before the dead dial has failed: wait for the route's own event.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = routes.recv().await.unwrap();
            if event.host_id == host.host_id && event.state == RouteState::Disconnected {
                break;
            }
        }
    })
    .await
    .expect("the dead direct route is retired");
    assert_eq!(GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id), None);
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    cleanup(root, task).await;
}

#[tokio::test]
async fn mutation_over_lost_direct_is_not_resent_over_relay() {
    let id = "5b0f3a52-9d7e-4c1b-8f2a-6e4d3c2b1a09";
    let not_found = move || async move {
        (
            axum::http::StatusCode::NOT_FOUND,
            Json(
                json!({"error":{"code":"OPERATION_NOT_FOUND","message":"missing","retryable":false,"requestId":id,"details":{}}}),
            ),
        )
    };
    let relay_posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = relay_posts.clone();
    let relay = Router::new()
        .route("/api/v1/workspace/operations/{id}", get(not_found))
        .route(
            "/api/v1/workspace/projects",
            post(move || {
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    "unexpected relay mutation"
                }
            }),
        );
    let (root, service, host, task) = fixture_direct_race(relay).await;
    // The direct adapter answers reads, then drops the direct link mid-mutation.
    let drop_slot: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let drop_for_route = std::sync::Arc::clone(&drop_slot);
    let direct = task
        .spawn_direct(
            Router::new()
                .route("/api/v1/capabilities", get(|| async { Json(caps("a")) }))
                .route("/api/v1/workspace/operations/{id}", get(not_found))
                .route(
                    "/api/v1/workspace/projects",
                    post(move || {
                        let drop_for_route = std::sync::Arc::clone(&drop_for_route);
                        async move {
                            if let Some(tx) = drop_for_route.lock().unwrap().as_ref() {
                                let _ = tx.send(true);
                            }
                            std::future::pending::<&'static str>().await
                        }
                    }),
                ),
        )
        .await;
    *drop_slot.lock().unwrap() = Some(direct.shutdown.clone());
    publish_direct(&host, direct.origin.clone());
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::RegisterProject {
                    request: m::RegisterRequest {
                        request_id: id.into(),
                        repo_path: "/same".into(),
                    },
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "HOST_UNAVAILABLE");
    assert!(error.ambiguous);
    assert_eq!(relay_posts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id), None);
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    direct.shutdown().await;
    cleanup(root, task).await;
}

#[tokio::test]
async fn file_read_over_lost_direct_retries_once_over_relay() {
    let mut direct_caps = caps("a");
    direct_caps["capabilities"] = json!([
        "directoryBrowseV1",
        "machineWorkspaceV1",
        "pairedFileReadV1"
    ]);
    let relay_reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = relay_reads.clone();
    let relay = Router::new().route(
        "/api/v1/workspace/file-read",
        post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"resolvedPath":"/h/f","totalBytes":3,"offset":0,"data":"YWJj","eof":true,"version":"v1"}))
            }
        }),
    );
    let (root, service, host, task) = fixture_direct_race(relay).await;
    // The direct adapter answers the capability probe, then drops the direct link mid-file-read.
    let drop_slot: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let drop_for_route = std::sync::Arc::clone(&drop_slot);
    let direct = task
        .spawn_direct(
            Router::new()
                .route(
                    "/api/v1/capabilities",
                    get(move || {
                        let c = direct_caps.clone();
                        async move { Json(c) }
                    }),
                )
                .route(
                    "/api/v1/workspace/file-read",
                    post(move || {
                        let drop_for_route = std::sync::Arc::clone(&drop_for_route);
                        async move {
                            if let Some(tx) = drop_for_route.lock().unwrap().as_ref() {
                                let _ = tx.send(true);
                            }
                            std::future::pending::<&'static str>().await
                        }
                    }),
                ),
        )
        .await;
    *drop_slot.lock().unwrap() = Some(direct.shutdown.clone());
    publish_direct(&host, direct.origin.clone());
    let response = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::FileRead {
                    request: m::FileReadRequest {
                        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
                        session_id: None,
                        cwd: Some("/h".into()),
                        path: "f".into(),
                        offset: 0,
                        length: 3,
                        copy: false,
                        stream: false,
                    },
                },
            ),
        )
        .await;
    assert_eq!(relay_reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    match response.expect("file read falls back to the relay").result {
        OperationResult::FileRead(page) => assert_eq!(page.resolved_path, "/h/f"),
        other => panic!("unexpected result {other:?}"),
    }
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    direct.shutdown().await;
    cleanup(root, task).await;
}

#[test]
fn agent_control_routes_require_the_remote_capability_and_skip_the_journal() {
    use ferryx_agent_control_proto::AgentControlOp;
    let send = Operation::AgentControl {
        op: AgentControlOp::Send {
            session_id: "s-1".into(),
            text: "hi".into(),
            request_id: Some("same-id".into()),
            expected_conversation_id: None,
        },
        fence: None,
    };
    assert!(send.is_mutation());
    assert_eq!(send.agent_control_mutation_id().as_deref(), Some("same-id"));
    let route = send.route().expect("send route");
    assert_eq!(route.capability, Some("agentControlRemoteV1"));
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert!(
        body.get("supervisorFence").is_none(),
        "a person's send carries no fence"
    );
    assert_eq!(
        route.segments,
        vec!["agent-control", "sessions", "s-1", "send"]
    );
    assert_eq!(route.method, Method::POST);
    assert!(
        route.request_id.is_none(),
        "agent control does not enter the workspace journal"
    );
    assert!(!route.idempotent);

    // A supervisor's send carries its lease fence and account in the body.
    let fenced = Operation::AgentControl {
        op: AgentControlOp::Send {
            session_id: "s-1".into(),
            text: "hi".into(),
            request_id: Some("fenced-id".into()),
            expected_conversation_id: None,
        },
        fence: Some(ferryx_agent_control_proto::fence::SupervisorFence::new(
            "user-1", 7,
        )),
    };
    let route = fenced.route().expect("fenced send route");
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["supervisorFence"], 7);
    assert_eq!(body["supervisorAccount"], "user-1");
    assert_eq!(body["requestId"], "fenced-id");
    // The default bot's fence never names the bot, so an older host reads it unchanged.
    assert!(body.get("supervisorId").is_none());
    assert_eq!(route.bots_capability, None);

    // Another bot's fence names it and needs a host that tells bots apart.
    let work = Operation::AgentControl {
        op: AgentControlOp::Send {
            session_id: "s-1".into(),
            text: "hi".into(),
            request_id: Some("work-id".into()),
            expected_conversation_id: None,
        },
        fence: Some(
            ferryx_agent_control_proto::fence::SupervisorFence::new("user-1", 2).for_bot("work"),
        ),
    };
    let route = work.route().expect("work send route");
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["supervisorId"], "work");
    assert_eq!(body["supervisorFence"], 2);
    assert_eq!(route.bots_capability, Some("supervisorBotsV1"));

    // A new holder's fence push rides POST supervisor/fence behind its own capability.
    let push = Operation::SupervisorFence {
        account: "user-1".into(),
        fence: 8,
        supervisor_id: None,
    };
    let route = push.route().expect("fence push route");
    assert_eq!(route.capability, Some("supervisorFenceV1"));
    assert_eq!(route.bots_capability, None);
    assert_eq!(route.segments, vec!["supervisor", "fence"]);
    assert_eq!(route.method, Method::POST);
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body, serde_json::json!({ "account": "user-1", "fence": 8 }));
    let push = Operation::SupervisorFence {
        account: "user-1".into(),
        fence: 3,
        supervisor_id: Some("work".into()),
    };
    let route = push.route().expect("work fence push route");
    assert_eq!(route.bots_capability, Some("supervisorBotsV1"));
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({ "account": "user-1", "fence": 3, "supervisorId": "work" })
    );

    let wait = Operation::AgentControl {
        op: AgentControlOp::Wait {
            session_id: "s-1".into(),
            until: "idle".into(),
            instance: Some("epoch-1".into()),
            after_revision: Some("rev".into()),
            after: 4,
            timeout_ms: 300_000,
        },
        fence: None,
    };
    assert!(!wait.is_mutation());
    let route = wait.route().expect("wait route");
    assert_eq!(
        route.segments,
        vec!["agent-control", "sessions", "s-1", "wait"]
    );
    assert_eq!(route.method, Method::GET);
    assert_eq!(
        route.capability,
        Some(ferryx_agent_control_proto::AGENT_CONTROL_EPOCH_CURSOR_CAPABILITY)
    );
    assert!(route
        .query
        .iter()
        .any(|(key, value)| key == "instance" && value == "epoch-1"));
    assert_eq!(route.budget_secs, Some(315));
    assert!(route.idempotent);
    assert!(route.request_id.is_none());

    let v1_only = ["agentControlV1"];
    assert!(
        !v1_only.iter().any(|cap| Some(*cap) == route.capability),
        "a v1-only peer does not satisfy agentControlRemoteV1"
    );
}

#[test]
fn agent_control_spawn_rides_its_own_route_only_to_a_host_that_can_spawn() {
    use ferryx_agent_control_proto::AgentControlOp;
    let spawn = Operation::AgentControl {
        op: AgentControlOp::Spawn {
            agent: "claude".into(),
            cwd: "/w".into(),
            workspace_id: None,
            parent_session_id: Some("s-1".into()),
            name: None,
            prompt: Some("go".into()),
            command: None,
            args: Vec::new(),
            request_id: "spawn-r1".into(),
            profile: None,
        },
        fence: None,
    };
    assert!(spawn.is_mutation());
    assert_eq!(
        spawn.agent_control_mutation_id().as_deref(),
        Some("spawn-r1")
    );
    let route = spawn.route().expect("spawn route");
    assert_eq!(route.capability, Some("agentControlSpawnV1"));
    assert_eq!(route.segments, vec!["agent-control", "spawn"]);
    assert_eq!(route.method, Method::POST);
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"agent": "claude", "cwd": "/w", "parentSessionId": "s-1", "prompt": "go", "requestId": "spawn-r1"})
    );
    let bad_parent = Operation::AgentControl {
        op: AgentControlOp::Spawn {
            agent: "claude".into(),
            cwd: "/w".into(),
            workspace_id: None,
            parent_session_id: Some("../x".into()),
            name: None,
            prompt: None,
            command: None,
            args: Vec::new(),
            request_id: "spawn-r2".into(),
            profile: None,
        },
        fence: None,
    };
    assert!(bad_parent.route().is_err());
}

#[test]
fn a_delivery_rides_the_send_route_only_to_a_host_with_receipts() {
    use ferryx_agent_control_proto::AgentControlOp;
    let deliver = Operation::AgentControl {
        op: AgentControlOp::Deliver {
            session_id: "s-1".into(),
            text: "hi".into(),
            request_id: "sv-goal-r1-d1".into(),
            observe_ms: 20_000,
            expected_conversation_id: None,
        },
        fence: None,
    };
    assert!(deliver.is_mutation());
    assert_eq!(
        deliver.agent_control_mutation_id().as_deref(),
        Some("sv-goal-r1-d1")
    );
    let route = deliver.route().expect("delivery route");
    assert_eq!(route.capability, Some("agentControlReceiptsV1"));
    assert_eq!(
        route.segments,
        vec!["agent-control", "sessions", "s-1", "send"]
    );
    assert_eq!(route.method, Method::POST);
    assert!(route.request_id.is_none());
    // The host's readiness wait (10s), submit deadline (45s), the start wait (20s) and a margin.
    assert_eq!(route.budget_secs, Some(90));
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"text": "hi", "requestId": "sv-goal-r1-d1", "observeMs": 20_000})
    );
}

/// The capability gate on the real client path: a supervisor delivery to a host that does not
/// advertise `agentControlReceiptsV1` never reaches the host, and the hub holds it as a
/// capability hold with the claim released.
#[tokio::test]
async fn a_delivery_to_a_host_without_receipts_reaches_nothing_and_is_a_capability_hold() {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let send_route = Router::new().route(
        "/api/v1/agent-control/sessions/s-1/send",
        post(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"delivery": {"stage": "started"}}))
            }
        }),
    );
    // The fixture host advertises neither agent-control capability.
    let (root, service, host, task) = fixture(send_route).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::AgentControl {
                    op: ferryx_agent_control_proto::AgentControlOp::Deliver {
                        session_id: "s-1".into(),
                        text: "next step".into(),
                        request_id: "sv-goal-r1-d1".into(),
                        observe_ms: 20_000,
                        expected_conversation_id: None,
                    },
                    fence: None,
                },
            ),
        )
        .await
        .unwrap_err();
    cleanup(root, task).await;
    assert_eq!(error.code, "PAIRED_HOST_CAPABILITY_UNAVAILABLE");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing was sent to the host, so nothing was typed"
    );
    assert_eq!(
        ferryx_hub_proto::agent_control::Delivery::from_error_code(Some(error.code.as_str())),
        ferryx_hub_proto::agent_control::Delivery::Unsupported {
            code: "PAIRED_HOST_CAPABILITY_UNAVAILABLE".into()
        }
    );
}

#[tokio::test]
async fn conversation_guard_older_paired_host_fails_closed_with_capability_unsupported() {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let send_route = Router::new().route(
        "/api/v1/agent-control/sessions/s-1/send",
        post(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"receipt": {"ok": true}}))
            }
        }),
    );
    let (root, service, host, task) = fixture(send_route).await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::AgentControl {
                    op: ferryx_agent_control_proto::AgentControlOp::Send {
                        session_id: "s-1".into(),
                        text: "must-not-reach-older-host".into(),
                        request_id: Some("cg-req-1".into()),
                        expected_conversation_id: Some("conv-A".into()),
                    },
                    fence: None,
                },
            ),
        )
        .await
        .unwrap_err();
    cleanup(root, task).await;
    assert_eq!(
        error.code,
        ferryx_agent_control_proto::CAPABILITY_UNSUPPORTED_CODE
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "older paired host without agentControlConversationGuardV1 must never receive bytes"
    );
}

#[test]
fn episode_ack_body_is_optional_and_requires_the_episode_capability() {
    let route = Operation::AgentControl {
        op: ferryx_agent_control_proto::AgentControlOp::Acknowledge {
            session_id: "s-1".into(),
            expected_episode: Some("prompt:a".into()),
        },
        fence: None,
    }
    .route()
    .unwrap();
    assert_eq!(route.capability, Some("agentControlEpisodeAckV1"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(route.body.as_ref().unwrap()).unwrap(),
        json!({ "expectedEpisode": "prompt:a" })
    );
    let legacy = Operation::AgentControl {
        op: ferryx_agent_control_proto::AgentControlOp::Acknowledge {
            session_id: "s-1".into(),
            expected_episode: None,
        },
        fence: None,
    }
    .route()
    .unwrap();
    assert!(legacy.body.is_none());
    assert_eq!(legacy.capability, Some("agentControlAckV1"));
}

#[tokio::test]
async fn episode_ack_never_posts_to_a_v1_only_peer() {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let extra = Router::new().route(
        "/api/v1/agent-control/sessions/s-1/ack",
        post(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Json(json!({"session": {"sessionId": "s-1", "read": true}})) }
        }),
    );
    let (root, service, host, task) = fixture_identity_capabilities(
        extra,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        vec!["agentControlAckV1"],
    )
    .await;
    let error = MachineClient::new()
        .execute(
            &service,
            request(
                &host,
                Operation::AgentControl {
                    op: ferryx_agent_control_proto::AgentControlOp::Acknowledge {
                        session_id: "s-1".into(),
                        expected_episode: Some("prompt:a".into()),
                    },
                    fence: None,
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "PAIRED_HOST_CAPABILITY_UNAVAILABLE");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    cleanup(root, task).await;
}

#[test]
fn discover_repos_route_and_desktop_id_rewrite() {
    let op = Operation::DiscoverRepos {
        path: Some("~/src".into()),
        depth: Some(2),
        include_hidden: false,
    };
    assert!(!op.is_mutation());
    let route = op.route().expect("discovery route");
    assert_eq!(route.capability, Some("repoDiscoveryV1"));
    assert_eq!(route.segments, vec!["fs", "repositories"]);
    assert_eq!(route.method, Method::GET);
    assert!(route.idempotent);
    assert!(route.request_id.is_none());
    assert_eq!(route.response_limit, m::DIRECTORY_JSON_MAX_BYTES);
    assert_eq!(
        route.query,
        vec![
            ("path".to_owned(), "~/src".to_owned()),
            ("depth".to_owned(), "2".to_owned()),
            ("includeHidden".to_owned(), "false".to_owned()),
        ]
    );
    for depth in [0, 5] {
        let error = Operation::DiscoverRepos {
            path: None,
            depth: Some(depth),
            include_hidden: true,
        }
        .route()
        .err()
        .expect("out-of-range depth is refused");
        assert_eq!(error.code, "INVALID_REQUEST");
    }
    let wire: m::Repositories = serde_json::from_value(json!({
        "path": "/home/a",
        "repos": [
            {"repoRoot": "/home/a/app", "isLinkedWorktree": false, "gitCommonDir": "/home/a/app/.git",
             "branch": "main", "registeredWorkspaceId": "project-a"},
            {"repoRoot": "/home/a/wt", "isLinkedWorktree": true, "gitCommonDir": "/home/a/app/.git",
             "branch": null, "registeredWorkspaceId": null}
        ],
        "truncated": true,
        "elapsedMs": 12
    }))
    .unwrap();
    let mapped = discovered_repos("host-1", wire).unwrap();
    assert!(mapped.truncated);
    assert_eq!(
        mapped.repos[0].registered_workspace_id,
        Some(super::projects::id("host-1", "project-a"))
    );
    assert_eq!(
        mapped.repos[0].remote_workspace_id.as_deref(),
        Some("project-a")
    );
    assert!(mapped.repos[1].registered_workspace_id.is_none());
    let encoded = serde_json::to_value(&mapped.repos[1]).unwrap();
    assert!(encoded.get("registeredWorkspaceId").is_none());
    assert_eq!(
        encoded["target"],
        json!({"kind": "pairedDaemon", "hostId": "host-1"})
    );
}

fn layout_tab(id: &str, session: &str) -> m::SharedTab {
    m::SharedTab {
        content: None,
        id: id.into(),
        kind: "terminal".into(),
        label: id.into(),
        pinned: false,
        pane_tree: Some(m::SharedPane::leaf(format!("leaf-{id}"), session)),
    }
}

#[test]
fn layout_operations_route_to_the_layout_capability() {
    let read = Operation::LayoutGet {
        workspace_id: "ws-1".into(),
        worktree_key: None,
        after_revision: None,
    };
    assert!(!read.is_mutation());
    let route = read.route().expect("route succeeds");
    assert_eq!(route.capability, Some("layoutSyncV1"));
    assert_eq!(route.segments, vec!["workspace", "layout"]);
    assert_eq!(route.method, Method::GET);
    assert_eq!(
        route.query,
        vec![("workspaceId".to_string(), "ws-1".to_string())]
    );
    // A plain read is not a poll: no budget override, the transport default applies.
    assert_eq!(route.budget_secs, None);
    assert!(!route.conflict_is_answer);
    assert!(route.idempotent);

    // A worktree bucket rides the query as `worktreeKey`.
    let scoped = Operation::LayoutGet {
        workspace_id: "ws-1".into(),
        worktree_key: Some("wt:feature-a".into()),
        after_revision: None,
    };
    let route = scoped.route().expect("route succeeds");
    assert_eq!(
        route.query,
        vec![
            ("workspaceId".to_string(), "ws-1".to_string()),
            ("worktreeKey".to_string(), "wt:feature-a".to_string()),
        ]
    );

    // A long-poll must outlast the host's 25 s park, so it gets its own budget.
    let poll = Operation::LayoutGet {
        workspace_id: "ws-1".into(),
        worktree_key: None,
        after_revision: Some(4),
    };
    let route = poll.route().expect("route succeeds");
    assert_eq!(
        route.query,
        vec![
            ("workspaceId".to_string(), "ws-1".to_string()),
            ("afterRevision".to_string(), "4".to_string()),
        ]
    );
    assert_eq!(route.budget_secs, Some(40));
    assert!(route.idempotent, "a poll is a repeatable read");

    let write = Operation::LayoutPut {
        workspace_id: "ws-1".into(),
        worktree_key: None,
        base_revision: 4,
        tabs: vec![layout_tab("t1", "s1")],
    };
    assert!(write.is_mutation());
    let route = write.route().expect("route succeeds");
    assert_eq!(route.capability, Some("layoutSyncV1"));
    assert_eq!(route.segments, vec!["workspace", "layout"]);
    assert_eq!(route.method, Method::PUT);
    // A stale base answers 409 with the stored document; that body is the caller's result.
    assert!(route.conflict_is_answer);
    // No journal id: the base revision is what makes a replay a no-op.
    assert_eq!(route.request_id, None);
    assert!(route.idempotent);
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["workspaceId"], "ws-1");
    assert_eq!(body["baseRevision"], 4);
    assert!(
        body.get("worktreeKey").is_none(),
        "a workspace-level write omits the key rather than sending null"
    );
    assert_eq!(
        body["tabs"],
        json!([{
            "id": "t1",
            "kind": "terminal",
            "label": "t1",
            "pinned": false,
            "paneTree": {"type": "leaf", "leafId": "leaf-t1", "backendSessionId": "s1"},
        }])
    );

    // A scoped write carries the bucket in the body; the route itself stays query-free.
    let scoped_write = Operation::LayoutPut {
        workspace_id: "ws-1".into(),
        worktree_key: Some("wt:feature-a".into()),
        base_revision: 1,
        tabs: vec![],
    };
    let route = scoped_write.route().expect("route succeeds");
    assert!(
        route.query.is_empty(),
        "the selector rides the body, not the query"
    );
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["worktreeKey"], "wt:feature-a");
    assert_eq!(body["baseRevision"], 1);
}

#[test]
fn view_operations_route_to_the_workspace_view_capability() {
    let poll = Operation::ViewGet {
        workspace_id: "ws-1".into(),
        after_revision: Some(2),
    };
    assert!(!poll.is_mutation());
    let route = poll.route().expect("route succeeds");
    assert_eq!(route.capability, Some("workspaceViewV1"));
    assert_eq!(route.segments, vec!["workspace", "view"]);
    assert_eq!(route.budget_secs, Some(40));

    let write = Operation::ViewPut {
        workspace_id: "ws-1".into(),
        base_revision: 2,
        worktree_order: Some(vec!["main".into()]),
        read: vec![],
    };
    assert!(write.is_mutation());
    let route = write.route().expect("route succeeds");
    assert_eq!(route.method, Method::PUT);
    assert!(route.conflict_is_answer);
    assert!(route.idempotent);
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["baseRevision"], 2);
    assert_eq!(body["worktreeOrder"], json!(["main"]));
}

/// The fixture is the exact `operation` object the UI test asserts it passes to
/// `paired_host_operation`.
#[test]
fn ui_revision_operations_deserialize_at_the_command_boundary() {
    let operations: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../../docs/evidence/paired-daemon/fixtures/revision-operations.json"
    ))
    .expect("fixture parses");
    let parsed: Vec<Operation> = operations
        .into_iter()
        .map(|operation| {
            serde_json::from_value::<OperationRequest>(
                json!({"hostId": "host-1", "generation": "7", "operation": operation}),
            )
            .expect("the UI's request deserializes")
            .operation
        })
        .collect();

    assert!(matches!(
        parsed.as_slice(),
        [
            Operation::LayoutGet {
                after_revision: Some(4),
                ..
            },
            Operation::LayoutPut {
                base_revision: 4,
                ..
            },
            Operation::ViewGet {
                after_revision: Some(2),
                ..
            },
            Operation::ViewPut {
                base_revision: 2,
                ..
            },
        ]
    ));
}

#[test]
fn layout_operations_carry_their_contract_kind_names() {
    let read = Operation::LayoutGet {
        workspace_id: "ws-1".into(),
        worktree_key: None,
        after_revision: None,
    };
    assert_eq!(
        serde_json::to_value(&read).unwrap(),
        json!({"kind": "layoutGet", "workspaceId": "ws-1"}),
        "an absent afterRevision is omitted, not null"
    );
    let poll = Operation::LayoutGet {
        workspace_id: "ws-1".into(),
        worktree_key: None,
        after_revision: Some(2),
    };
    assert_eq!(
        serde_json::to_value(&poll).unwrap(),
        json!({"kind": "layoutGet", "workspaceId": "ws-1", "afterRevision": 2})
    );
    let scoped = Operation::LayoutGet {
        workspace_id: "ws-1".into(),
        worktree_key: Some("main".into()),
        after_revision: None,
    };
    assert_eq!(
        serde_json::to_value(&scoped).unwrap(),
        json!({"kind": "layoutGet", "workspaceId": "ws-1", "worktreeKey": "main"})
    );
    let write = Operation::LayoutPut {
        workspace_id: "ws-1".into(),
        worktree_key: None,
        base_revision: 2,
        tabs: vec![],
    };
    assert_eq!(
        serde_json::to_value(&write).unwrap(),
        json!({"kind": "layoutPut", "workspaceId": "ws-1", "baseRevision": 2, "tabs": []})
    );
    // Round-trip: the same bytes the desktop sends decode back to the same operation.
    for operation in [read, poll, scoped, write] {
        let encoded = serde_json::to_vec(&operation).unwrap();
        let decoded: Operation = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&operation).unwrap()
        );
    }
}

#[test]
fn agent_control_codes_survive_remote_error_projection_without_leaking_prose() {
    let codes = [
        "SPAWN_LIMIT",
        "AGENT_NOT_INSTALLED",
        "DAEMON_DRAINING",
        "DAEMON_RETIRING",
        "HANDOVER_BUSY",
        "SPAWN_FAILED",
        "TARGET_EXPIRED",
        "PROVIDER_OWNED",
        "CAPTURE_UNSUPPORTED",
        "STALE_SUPERVISOR_FENCE",
    ];
    for code in codes {
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": code,
                "message": "Bearer fixture-secret",
                "retryable": false,
                "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
                "details": {"secret": "fixture-secret"}
            }
        }))
        .unwrap();
        let err = map_operation_http_error(reqwest::StatusCode::CONFLICT, None, None, &body);
        assert_eq!(err.code, code, "expected {code} to survive");
        assert!(!format!("{err:?}").contains("fixture-secret"));

        let bare = serde_json::to_vec(&json!({
            "code": code,
            "message": "Bearer fixture-secret",
            "retryable": false,
            "requestId": "3941b9de-b16d-4d9a-ae0a-118f90fd91f4",
            "details": {}
        }))
        .unwrap();
        let err2 =
            map_operation_http_error(reqwest::StatusCode::UNPROCESSABLE_ENTITY, None, None, &bare);
        assert_eq!(err2.code, code, "expected bare {code} to survive");
    }
}

/// The three standby peer operations ride their own `supervisor/peer/*` POST routes behind
/// `supervisorPeerV1`, end-to-end only; a read is idempotent, a converse or control is not.
#[test]
fn supervisor_peer_operations_ride_end_to_end_only_peer_routes() {
    use ferryx_daemon_client::daemon::protocol::SupervisorReadAction;
    let peer = ferryx_daemon_client::remote::server::supervisor_api::SUPERVISOR_PEER_CAPABILITY;
    let read = Operation::SupervisorRead {
        request: SupervisorReadAction::Snapshot,
        supervisor_id: None,
    };
    let converse = Operation::SupervisorConverse {
        input: json!({"text": "hi", "mentions": [], "requestId": "r1"}),
        supervisor_id: None,
    };
    let control = Operation::SupervisorControl {
        action: json!({"action": "setPaused", "laneKey": "l", "paused": true}),
        supervisor_id: None,
    };
    for (operation, path, body) in [
        (&read, "read", json!({"view": "snapshot"})),
        (
            &converse,
            "converse",
            json!({"text": "hi", "mentions": [], "requestId": "r1"}),
        ),
        (
            &control,
            "control",
            json!({"action": "setPaused", "laneKey": "l", "paused": true}),
        ),
    ] {
        let route = operation.route().expect("peer route");
        assert_eq!(route.segments, vec!["supervisor", "peer", path]);
        assert_eq!(route.method, Method::POST);
        assert_eq!(route.capability, Some(peer));
        assert!(route.e2e_only, "{path} must never ride the plaintext relay");
        let sent: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
        assert_eq!(sent, body, "{path}");
    }
    assert!(!read.is_mutation() && read.route().unwrap().idempotent);
    assert!(converse.is_mutation() && !converse.route().unwrap().idempotent);
    assert!(control.is_mutation() && !control.route().unwrap().idempotent);
    let decoded: SupervisorReadAction =
        serde_json::from_slice(read.route().unwrap().body.as_ref().unwrap()).unwrap();
    assert_eq!(decoded, SupervisorReadAction::Snapshot);
}

/// A standby's read of its holder carries the whole fleet: a real 74-pane holder answered the
/// panel read with 149,202 bytes, past the 64 KiB machine JSON default. Every read view takes
/// the supervisor read cap, which leaves room for several times that fleet.
#[test]
fn every_supervisor_read_view_accepts_a_real_holder_panel() {
    use ferryx_daemon_client::daemon::protocol::SupervisorReadAction;
    const MEASURED_PANEL_BYTES: usize = 149_202;
    for request in [
        SupervisorReadAction::Snapshot,
        SupervisorReadAction::Panel,
        SupervisorReadAction::Memory,
        SupervisorReadAction::Prs,
        SupervisorReadAction::Fleet,
        SupervisorReadAction::Role,
        SupervisorReadAction::Transcript { cursor: None },
        SupervisorReadAction::Conversation {
            project_id: "p".into(),
            after: None,
        },
    ] {
        let route = Operation::SupervisorRead {
            request: request.clone(),
            supervisor_id: None,
        }
        .route()
        .unwrap();
        assert_eq!(
            route.response_limit,
            m::SUPERVISOR_READ_JSON_MAX_BYTES,
            "{request:?}"
        );
        assert!(
            route.response_limit >= 8 * MEASURED_PANEL_BYTES,
            "{request:?}"
        );
    }
}

/// A memory exchange carries one full page (up to `EXCHANGE_PAGE_BYTES`, about 145 memories at
/// the content cap) each way: under the 64 KiB machine JSON default every round past that failed
/// `PAYLOAD_TOO_LARGE` and holder-to-standby sync stalled. A chat answer carries up to 8 recalled
/// memories of `MEMORY_CONTENT_MAX_BYTES` each.
#[test]
fn peer_memory_sync_and_chat_carry_a_full_page_and_a_full_recall() {
    use ferryx_hub_proto::sync::{
        EXCHANGE_BODY_MAX, EXCHANGE_PAGE_BYTES, MEMORY_CONTENT_MAX_BYTES,
    };
    let pushed = "m".repeat(EXCHANGE_PAGE_BYTES);
    let sync = Operation::SupervisorPeerMemorySync {
        exchange: json!({ "fromMachineId": "mach-a", "pushed": [pushed], "pullSince": null }),
    }
    .route()
    .expect("a full pushed page is sent, not refused PAYLOAD_TOO_LARGE");
    assert_eq!(sync.response_limit, EXCHANGE_BODY_MAX);
    assert!(sync.response_limit > EXCHANGE_PAGE_BYTES);
    assert!(sync.response_limit > m::MACHINE_JSON_MAX_BYTES);

    let chat = Operation::SupervisorPeerChat {
        op: json!({ "op": "sendTurn", "threadId": "t", "input": { "prompt": "hi" } }),
        supervisor_id: None,
    }
    .route()
    .unwrap();
    assert_eq!(chat.response_limit, m::SUPERVISOR_READ_JSON_MAX_BYTES);
    assert!(chat.response_limit >= 2 * 8 * MEMORY_CONTENT_MAX_BYTES);
}

/// A chat turn is sent up to the holder's own limit, the bot id every current peer gets included,
/// and refused one byte past it before anything is sent.
#[test]
fn a_chat_turn_is_sent_up_to_the_holders_limit() {
    let limit = ferryx_hub_proto::supervisor_chat::SEND_TURN_BODY_MAX;
    let stamped = |image: usize| {
        let mut route = Operation::SupervisorPeerChat {
            op: json!({ "op": "sendTurn", "image": "x".repeat(image) }),
            supervisor_id: None,
        }
        .route()?;
        stamp_bot_id(&mut route, true)?;
        route.check_body()?;
        Ok::<_, ClientError>(route.body.unwrap().len())
    };
    let envelope = stamped(0).unwrap();

    assert_eq!(stamped(limit - envelope).unwrap(), limit);
    assert_eq!(
        stamped(limit - envelope + 1).unwrap_err().code,
        CHAT_TURN_TOO_LARGE
    );
}

/// A legacy pairing without the host's end-to-end attach key is refused with
/// `REPAIR_REQUIRED` for every operation (regular HTTP and supervisor peer) before any
/// network request is sent.
#[tokio::test]
async fn a_legacy_pairing_without_an_attach_key_is_refused_before_anything_is_sent() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let (origin, server) = serve(Router::new().fallback(move || {
        let counted = counted.clone();
        async move {
            counted.fetch_add(1, Ordering::SeqCst);
            Json(json!({"ok": true}))
        }
    }))
    .await;
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let data_dir = root.path().join("data");
    let host = {
        let data_dir = data_dir.clone();
        let origin = origin.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let mut store =
                super::super::inventory::Inventory::open_test_loopback(&data_dir).unwrap();
            let view = store
                .pair(&super::super::inventory::Pairing {
                    relay_origin: origin,
                    machine_id: "a".into(),
                    display_label: "legacy".into(),
                    device_token: "fixture-secret".into(),
                    grant_scope: super::super::inventory::GrantScope::Machine,
                })
                .unwrap();
            Ok(view)
        })
        .await
        .unwrap()
    };
    let service = PairedHostService::open_test_loopback(data_dir);
    for operation in [
        Operation::Capabilities,
        Operation::Directories {
            path: None,
            include_hidden: false,
        },
        Operation::SupervisorRead {
            request: ferryx_daemon_client::daemon::protocol::SupervisorReadAction::Snapshot,
            supervisor_id: None,
        },
    ] {
        let error = MachineClient::new()
            .execute(&service, request(&host, operation))
            .await
            .unwrap_err();
        assert_eq!(error.code, "REPAIR_REQUIRED");
    }
    server.abort();
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "no HTTP request may reach the plaintext relay without an attach key"
    );
}

/// Every relay WebSocket (supervisor events and terminal attach) is refused with
/// `REPAIR_REQUIRED` when the pairing has no end-to-end attach key: nothing hits the network.
#[tokio::test]
async fn sockets_without_an_attach_key_open_no_socket() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    let (origin, server) = serve(Router::new().fallback(move || {
        let counted = counted.clone();
        async move {
            counted.fetch_add(1, Ordering::SeqCst);
            Json(json!({"ticket": "t"}))
        }
    }))
    .await;
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let data_dir = root.path().join("data");
    let host = {
        let data_dir = data_dir.clone();
        let origin = origin.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            let mut store =
                super::super::inventory::Inventory::open_test_loopback(&data_dir).unwrap();
            let view = store
                .pair(&super::super::inventory::Pairing {
                    relay_origin: origin,
                    machine_id: "a".into(),
                    display_label: "legacy".into(),
                    device_token: "fixture-secret".into(),
                    grant_scope: super::super::inventory::GrantScope::Machine,
                })
                .unwrap();
            Ok(view)
        })
        .await
        .unwrap()
    };
    let service = PairedHostService::open_test_loopback(data_dir);
    let opened = MachineClient::new()
        .open_supervisor_events(&service, host.host_id.clone(), host.generation)
        .await;
    assert_eq!(
        opened.err().map(|error| error.code),
        Some("REPAIR_REQUIRED".to_owned())
    );
    let descriptor = crate::terminal_transport::Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let terminal = MachineClient::new()
        .attach_terminal(&service, &descriptor, false)
        .await;
    assert_eq!(
        terminal.err().map(|error| error.code),
        Some("REPAIR_REQUIRED".to_owned())
    );
    server.abort();
    ferryx_foundation::blocking::run_blocking(move || {
        root.close().unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "no socket request may reach the plaintext relay without an attach key"
    );
}

// Peer reads are end-to-end only, so the wire body is checked on the route a send builds.
#[test]
fn supervisor_peer_operations_serialize_supervisor_id_by_peer_capability() {
    use ferryx_daemon_client::daemon::protocol::SupervisorReadAction;
    let bots = ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY;
    let sent = |supervisor_id: Option<&str>, peer_tells_bots_apart: bool| {
        let mut route = Operation::SupervisorRead {
            request: SupervisorReadAction::Snapshot,
            supervisor_id: supervisor_id.map(str::to_owned),
        }
        .route()
        .unwrap();
        stamp_bot_id(&mut route, peer_tells_bots_apart).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&route.body.unwrap()).unwrap();
        (route.bots_capability, body.get("supervisorId").cloned())
    };

    assert_eq!(sent(None, true), (None, Some(json!("default"))));
    assert_eq!(sent(Some("default"), false), (None, None));
    assert_eq!(sent(Some("work"), true), (Some(bots), Some(json!("work"))));
    // A peer without the capability is refused `work` by `bots_capability` before any send.
    assert_eq!(sent(Some("work"), false).0, Some(bots));
}

/// A peer without `supervisorAgentMemorySyncV1` gets the body of today, byte for byte.
#[test]
fn a_memory_exchange_carries_agent_memory_only_to_a_peer_that_syncs_it() {
    let old = json!({ "fromMachineId": "mach-a", "pushed": [], "pullSince": 0 });
    let mut new = old.clone();
    new["agentMemory"] = json!({ "harnesses": [{ "harness": "mhc", "pullSince": 0, "rows": [] }] });
    let sent = |exchange: &serde_json::Value, peer_syncs_agents: bool| {
        let operation = Operation::SupervisorPeerMemorySync {
            exchange: exchange.clone(),
        };
        let mut route = operation.route().unwrap();
        strip_agent_memory(&mut route, &operation, peer_syncs_agents).unwrap();
        route.body.unwrap()
    };
    assert_eq!(sent(&new, false), sent(&old, true));
    let kept: serde_json::Value = serde_json::from_slice(&sent(&new, true)).unwrap();
    assert_eq!(kept["agentMemory"], new["agentMemory"]);
}

/// The frontend hands `Operation` to the daemon: an explicit `null` must not fence `default`.
#[test]
fn a_fence_push_refuses_a_supervisor_id_that_is_not_a_bot_id() {
    let push = |id: Option<serde_json::Value>| {
        let mut body = json!({"kind": "supervisorFence", "account": "user-1", "fence": 3});
        if let Some(id) = id {
            body["supervisorId"] = id;
        }
        serde_json::from_value::<Operation>(body)
    };
    for bad in [
        json!(null),
        json!(7),
        json!(""),
        json!("No Such Bot"),
        json!("a".repeat(33)),
    ] {
        assert!(push(Some(bad.clone())).is_err(), "supervisorId {bad}");
    }
    assert!(matches!(
        push(None),
        Ok(Operation::SupervisorFence {
            supervisor_id: None,
            ..
        })
    ));
    assert!(matches!(
        push(Some(json!("work"))),
        Ok(Operation::SupervisorFence { supervisor_id: Some(id), .. }) if id == "work"
    ));
}

#[test]
fn resource_processes_and_kill_process_routes_are_e2e_only_and_preserve_error_codes() {
    let list_all: Operation =
        serde_json::from_value(json!({ "kind": "resourceProcesses" })).unwrap();
    assert!(!list_all.is_mutation());
    let route = list_all.route().expect("list route");
    assert_eq!(route.method, Method::GET);
    assert_eq!(route.segments, vec!["resources", "processes"]);
    assert_eq!(route.capability, Some("resourceProcessesV1"));
    assert!(route.e2e_only);
    assert!(route.idempotent);
    assert_eq!(route.response_limit, m::PROCESS_LIST_JSON_MAX_BYTES);
    assert!(route.query.is_empty());

    let list_session = Operation::ResourceProcesses {
        session_id: Some("sess-1".into()),
    };
    let route = list_session.route().expect("session list route");
    assert_eq!(route.query, vec![("sessionId".into(), "sess-1".into())]);

    let bad_session = Operation::ResourceProcesses {
        session_id: Some("".into()),
    };
    assert_eq!(bad_session.route().err().unwrap().code, "INVALID_REQUEST");

    let kill: Operation = serde_json::from_value(json!({
        "kind": "killProcess",
        "pid": 4321,
        "startedAt": 99_000u64,
    }))
    .unwrap();
    assert!(kill.is_mutation());
    let route = kill.route().expect("kill route");
    assert_eq!(route.method, Method::POST);
    assert_eq!(route.segments, vec!["resources", "processes", "kill"]);
    assert_eq!(route.capability, Some("resourceProcessesV1"));
    assert!(route.e2e_only);
    assert!(!route.idempotent);
    assert_eq!(route.request_id, None);
    let body: serde_json::Value = serde_json::from_slice(route.body.as_ref().unwrap()).unwrap();
    assert_eq!(body, json!({ "pid": 4321, "startedAt": 99_000u64 }));

    let zero_kill = Operation::KillProcess {
        pid: 0,
        started_at: None,
    };
    assert_eq!(zero_kill.route().err().unwrap().code, "INVALID_REQUEST");

    for code in [
        "PROCESS_NOT_FOUND",
        "PROCESS_PROTECTED",
        "PROCESS_IDENTITY_MISMATCH",
        "PERMISSION_DENIED",
    ] {
        let projected = project_remote_error(m::MachineError {
            code: code.into(),
            message: "remote prose".into(),
            retryable: false,
            request_id: "00000000-0000-0000-0000-000000000000".into(),
            details: Default::default(),
        });
        assert_eq!(projected.code, code);
        assert!(!projected.message.contains("remote prose"));
    }
}

#[tokio::test]
async fn a_failed_capability_probe_sends_no_close() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let failures = std::sync::Arc::new(AtomicUsize::new(0));
    let changes = std::sync::Arc::new(AtomicUsize::new(0));
    let root = ferryx_foundation::blocking::run_blocking(|| Ok(tempfile::tempdir().unwrap()))
        .await
        .unwrap();
    let (probe, seen) = (failures.clone(), changes.clone());
    let gateway = Router::new()
        .route(
            "/api/v1/capabilities",
            get(move || {
                let failing = probe
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok();
                async move {
                    use axum::response::IntoResponse;
                    if failing {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        Json(caps("a")).into_response()
                    }
                }
            }),
        )
        .fallback(move |method: axum::http::Method| {
            if method != axum::http::Method::GET {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            async { axum::http::StatusCode::NOT_FOUND }
        });
    let relay = MockE2eRelay::spawn("a", gateway).await;
    let service = PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    failures.store(1, Ordering::SeqCst);

    let closed = crate::daemon_route::close_session_as(
        &service,
        &host.host_id,
        host.generation,
        &m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(7),
            session_id: uuid::Uuid::new_v4().to_string(),
        },
        true,
        &uuid::Uuid::new_v4().to_string(),
    )
    .await;

    assert!(closed.is_err(), "{closed:?}");
    assert_eq!(changes.load(Ordering::SeqCst), 0, "a close was sent");
    cleanup(root, relay).await;
}

#[test]
fn rd_agent_error_envelopes_preserve_typed_rd_codes_through_projection() {
    for (status, code) in [
        (reqwest::StatusCode::CONFLICT, "RD_HOST_DISABLED"),
        (reqwest::StatusCode::CONFLICT, "RD_AGENT_DISABLED"),
        (reqwest::StatusCode::CONFLICT, "RD_INPUT_DISABLED"),
        (reqwest::StatusCode::CONFLICT, "RD_CLIPBOARD_DISABLED"),
        (reqwest::StatusCode::CONFLICT, "RD_DRIVER_REQUIRED"),
        (reqwest::StatusCode::CONFLICT, "RD_DRIVER_BUSY"),
        (reqwest::StatusCode::CONFLICT, "RD_DRIVER_EXPIRED"),
        (reqwest::StatusCode::CONFLICT, "RD_HANDOFF_ACTIVE"),
        (reqwest::StatusCode::FORBIDDEN, "RD_PERMISSION_DENIED"),
        (reqwest::StatusCode::CONFLICT, "RD_SHARE_LIMIT"),
        (reqwest::StatusCode::FORBIDDEN, "RD_SHARE_REFUSED"),
        (reqwest::StatusCode::FORBIDDEN, "RD_SHARE_RELAY_REQUIRED"),
        (reqwest::StatusCode::CONFLICT, "RD_SHARE_UNSUPPORTED"),
        (
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            "RD_SCREENSHOT_TOO_LARGE",
        ),
        (reqwest::StatusCode::SERVICE_UNAVAILABLE, "RD_NO_DISPLAY"),
        (
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "RD_SESSION_DISCONNECTED",
        ),
    ] {
        let envelope = m::ErrorEnvelope {
            error: m::MachineError {
                code: code.into(),
                message: "remote desktop refusal".into(),
                retryable: false,
                request_id: "11111111-1111-1111-1111-111111111111".into(),
                details: Default::default(),
            },
        };
        let bytes = serde_json::to_vec(&envelope).expect("encode envelope");
        let mapped = map_operation_http_error(status, None, None, &bytes);
        assert_eq!(mapped.code, code, "status {status} lost typed code {code}");
        assert_eq!(
            mapped.machine_error.as_ref().map(|m| m.code.as_str()),
            Some(code)
        );
    }
}

/// Answers the share route `action` with `answer` and reports the request body it got.
fn share_route(
    action: &str,
    answer: Vec<u8>,
) -> (Router, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
    let (seen, requests) = tokio::sync::mpsc::unbounded_channel();
    let route = Router::new().route(
        &format!("/api/v1/remote-desktop/share/{action}"),
        post(move |body: axum::body::Bytes| async move {
            seen.send(body.to_vec()).unwrap();
            ([("content-type", "application/octet-stream")], answer)
        }),
    );
    (route, requests)
}

#[tokio::test]
async fn share_operations_carry_the_binary_wire_bodies_and_read_json() {
    use crate::rd_share;
    use ferryx_daemon_client::daemon::protocol::RdShareScope;
    use ferryx_rd_proto::{
        ShareGrantIssueRequest, ShareGrantIssueResponse, ShareGrantListRequest,
        ShareGrantListResponse, ShareGrantRedeemRequest, ShareGrantRedeemResponse,
        ShareGrantRevokeRequest, ShareGrantRevokeResponse, ShareGrantSummary, ShareScope,
        WireCodec,
    };
    for (op, request, answer, expected) in [
        (
            RdShareOp::Issue {
                label: "Alice".into(),
                scope: RdShareScope::Control,
                ttl_secs: 3600,
            },
            ShareGrantIssueRequest {
                label: "Alice".into(),
                scope: ShareScope::Control,
                ttl_secs: 3600,
            }
            .encode(),
            ShareGrantIssueResponse {
                grant_id: "g".into(),
                scope: ShareScope::Control,
                ttl_secs: 3600,
                issued_at_unix: 1000,
                expires_at_unix: 4600,
                ticket: "t".into(),
            }
            .encode(),
            json!({"grantId": "g", "scope": "control", "issuedAtUnix": 1000, "expiresAtUnix": 4600,
                "ticket": "t", "ticketExpiresAtUnix": 1600}),
        ),
        (
            RdShareOp::List,
            ShareGrantListRequest {}.encode(),
            ShareGrantListResponse {
                grants: vec![ShareGrantSummary {
                    grant_id: "g".into(),
                    scope: ShareScope::Watch,
                    label: "Alice".into(),
                    issued_at_unix: 1000,
                    expires_at_unix: 4600,
                    active: true,
                }],
            }
            .encode(),
            json!({"shares": [{"grantId": "g", "scope": "watch", "label": "Alice",
                "issuedAtUnix": 1000, "expiresAtUnix": 4600, "joined": true}]}),
        ),
        (
            RdShareOp::Revoke {
                grant_id: "g".into(),
            },
            ShareGrantRevokeRequest {
                grant_id: "g".into(),
            }
            .encode(),
            ShareGrantRevokeResponse { revoked: true }.encode(),
            json!({"grantId": "g", "revoked": true}),
        ),
        (
            RdShareOp::Redeem {
                grant_id: "g".into(),
                ticket: "t".into(),
            },
            ShareGrantRedeemRequest {
                grant_id: "g".into(),
                ticket: "t".into(),
            }
            .encode(),
            ShareGrantRedeemResponse {
                scope: ShareScope::Watch,
                expires_at_unix: 4600,
            }
            .encode(),
            json!({"grantId": "g", "scope": "watch", "expiresAtUnix": 4600}),
        ),
    ] {
        let (route, mut requests) = share_route(rd_share::action(&op), answer.unwrap());
        let (root, service, host, relay) = fixture(route).await;
        let answer = MachineClient::new()
            .remote_desktop_share(
                &service,
                host.host_id.clone(),
                host.generation,
                &op,
                rd_share::encode(&op).unwrap(),
            )
            .await
            .unwrap_or_else(|error| panic!("{op:?}: {error:?}"));
        assert_eq!(requests.try_recv().unwrap(), request.unwrap(), "{op:?}");
        assert_eq!(rd_share::decode(&op, &answer).unwrap(), expected);
        cleanup(root, relay).await;
    }
}

#[tokio::test]
async fn only_a_share_opens_a_remote_desktop_without_a_machine_grant() {
    let (root, _service, mut host, relay) = fixture(Router::new()).await;
    assert!(check_remote_desktop_access(&host, None).is_ok());
    host.grant_scope = GrantScope::Mirror;
    let refused = check_remote_desktop_access(&host, None).unwrap_err();
    assert_eq!(refused.code, "MACHINE_ACCESS_REQUIRED");
    assert!(check_remote_desktop_access(&host, Some("ab12")).is_ok());
    for malformed in ["", "ab 12", "ab\r\n12"] {
        let refused = check_remote_desktop_access(&host, Some(malformed)).unwrap_err();
        assert_eq!(refused.code, "INVALID_REQUEST", "{malformed:?}");
    }
    cleanup(root, relay).await;
}

#[test]
fn browser_engine_and_profile_refusals_preserve_typed_codes_and_safe_details() {
    let error = |code: &str, details: serde_json::Value| m::MachineError {
        code: code.into(),
        message: "secret host path /Users/me".into(),
        retryable: false,
        request_id: "3941b9de-b16d-4d9a-ae0a-118f90fd91f4".into(),
        details: details.as_object().cloned().unwrap_or_default(),
    };

    let not_installed = project_remote_error(error(
        "BROWSER_ENGINE_NOT_INSTALLED",
        json!({"installable": false, "secret": "leak"}),
    ));
    assert_eq!(not_installed.code, "BROWSER_ENGINE_NOT_INSTALLED");
    assert_eq!(
        serde_json::to_value(&not_installed.details).unwrap(),
        json!({"installable": false})
    );

    let unsupported = project_remote_error(error(
        "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED",
        json!({"installedVersion": "155.0", "requiredVersion": "156.2", "secret": "leak"}),
    ));
    assert_eq!(unsupported.code, "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED");
    assert_eq!(
        serde_json::to_value(&unsupported.details).unwrap(),
        json!({"installedVersion": "155.0", "requiredVersion": "156.2"})
    );

    assert_eq!(
        project_remote_error(error("BROWSER_ENGINE_INSTALL_BUSY", json!({"secret": "x"}))).code,
        "BROWSER_ENGINE_INSTALL_BUSY"
    );
    assert_eq!(
        project_remote_error(error("BROWSER_PROFILE_IN_USE", json!({"secret": "x"}))).code,
        "BROWSER_PROFILE_IN_USE"
    );
}
