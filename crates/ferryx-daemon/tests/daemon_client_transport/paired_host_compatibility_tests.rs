use ferryx_daemon::daemon::client::*;
use ferryx_daemon::daemon::protocol::{
    DaemonRequest, DaemonResponse, SessionSummaryEntry, DAEMON_PROTOCOL_VERSION,
    HANDSHAKE_FULL_CAPABILITIES_V1, LIST_SESSION_SUMMARIES_CAPABILITY,
    LOCAL_SPLIT_LIFECYCLE_CAPABILITY,
};
use ferryx_daemon::remote::machine_protocol::Completeness;
use ferryx_foundation::ipc_error::IpcErrorCode;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn session_summaries_use_one_request_and_follow_connection_capabilities() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("summaries.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let client = DaemonClient::new_with_socket(socket);
    let expected = vec![
        SessionSummaryEntry {
            session_id: "owned".into(),
            cwd: Some("/workspace".into()),
            running: true,
            daemon_epoch: Some("9007199254740993".into()),
            incarnation: Some("inc-1".into()),
            target_epoch: Some("41".into()),
            role_pane: None,
            continuity: None,
        },
        SessionSummaryEntry {
            session_id: "legacy".into(),
            cwd: None,
            running: false,
            daemon_epoch: None,
            incarnation: None,
            target_epoch: None,
            role_pane: None,
            continuity: None,
        },
    ];
    for capable in [true, false, true] {
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let request: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(request, DaemonRequest::Handshake { .. }));
            let capabilities = if capable {
                vec![LIST_SESSION_SUMMARIES_CAPABILITY]
            } else {
                vec!["oldCapability"]
            };
            let handshake = json!({
                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(), "epoch": 1, "capabilities": capabilities,
            });
            writer
                .write_all(format!("{handshake}\n").as_bytes())
                .await
                .unwrap();
            let request: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let response = if capable {
                assert!(matches!(request, DaemonRequest::ListSessionSummaries));
                DaemonResponse::ListSessionSummariesOk {
                    epoch: 41,
                    completeness: Completeness::Partial,
                    sessions: expected.clone(),
                }
            } else {
                assert!(
                    matches!(request, DaemonRequest::Ping),
                    "legacy peer received an unknown request"
                );
                DaemonResponse::Pong
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes())
                .await
                .unwrap();
            assert!(
                lines.next_line().await.unwrap().is_none(),
                "only one request after handshake"
            );
        };
        let action = async {
            let summaries = client.list_session_summaries().await.unwrap();
            if capable {
                let summaries = summaries.expect("summaries");
                assert_eq!(summaries.completeness, Completeness::Partial);
                assert_eq!(summaries.sessions, expected);
                assert_eq!(*client.epoch.read(), Some(41));
            } else {
                assert_eq!(summaries, None);
                assert!(matches!(
                    client.send_request(DaemonRequest::Ping).await.unwrap(),
                    DaemonResponse::Pong
                ));
            }
            drop(client.connection.lock().await.take());
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn paired_host_lists_negotiate_once_on_the_request_connection() {
    use futures_util::FutureExt;
    for fallback in [false, true] {
        for supported in [false, true] {
            for kind in 0..4 {
                let root = tempfile::tempdir().unwrap();
                let socket = root.path().join("paired-lists.sock");
                let listener = tokio::net::UnixListener::bind(&socket).unwrap();
                let required = match kind {
                    0 => ferryx_paired_host_runtime::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY,
                    1 => ferryx_paired_host_runtime::platform_view::PAIRED_HOST_PLATFORM_CAPABILITY,
                    2 => ferryx_paired_host_runtime::route_view::PAIRED_HOST_ROUTE_CAPABILITY,
                    _ => "pairedHostInventoryV1",
                };
                let mut capabilities = vec!["pairedHostInventoryV1".to_string()];
                if supported {
                    capabilities.push(required.into());
                }
                let handshake_capabilities = if fallback {
                    Vec::<String>::new()
                } else {
                    let mut full = capabilities.clone();
                    full.push(HANDSHAKE_FULL_CAPABILITIES_V1.to_string());
                    full
                };
                let peer = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    let handshake: DaemonRequest =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
                    let response = json!({
                        "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                        "pid": 1, "epoch": 1,
                        "capabilities": handshake_capabilities,
                    });
                    writer
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                    if fallback {
                        let request: DaemonRequest =
                            serde_json::from_str(&lines.next_line().await.unwrap().unwrap())
                                .unwrap();
                        assert!(matches!(request, DaemonRequest::GetCapabilities));
                        let response = DaemonResponse::CapabilitiesOk {
                            capabilities: capabilities.clone(),
                        };
                        writer
                            .write_all(
                                format!("{}\n", serde_json::to_string(&response).unwrap())
                                    .as_bytes(),
                            )
                            .await
                            .unwrap();
                    }
                    if supported || kind == 3 {
                        let request: DaemonRequest =
                            serde_json::from_str(&lines.next_line().await.unwrap().unwrap())
                                .unwrap();
                        let response = match (kind, request) {
                            (0, DaemonRequest::PairedHostReachabilityList) => {
                                DaemonResponse::PairedHostReachabilityListOk {
                                    entries: Vec::new(),
                                }
                            }
                            (1, DaemonRequest::PairedHostPlatformList) => {
                                DaemonResponse::PairedHostPlatformListOk {
                                    entries: Vec::new(),
                                }
                            }
                            (2, DaemonRequest::PairedHostRouteList) => {
                                DaemonResponse::PairedHostRouteListOk {
                                    entries: Vec::new(),
                                }
                            }
                            (3, DaemonRequest::PairedHostList) => {
                                DaemonResponse::PairedHostListOk { hosts: Vec::new() }
                            }
                            other => panic!("unexpected exchange: {other:?}"),
                        };
                        writer
                            .write_all(
                                format!("{}\n", serde_json::to_string(&response).unwrap())
                                    .as_bytes(),
                            )
                            .await
                            .unwrap();
                    }
                    assert!(
                        lines.next_line().await.unwrap().is_none(),
                        "unsupported request must never be sent"
                    );
                    assert!(
                        listener.accept().now_or_never().is_none(),
                        "only one connection per list"
                    );
                };
                let client = DaemonClient::new_with_socket(socket);
                let action = async {
                    let present =
                        match kind {
                            0 => client.paired_host_reachability_list().await.unwrap().map(
                                |entries| {
                                    assert!(entries.is_empty());
                                },
                            ),
                            1 => client
                                .paired_host_platform_list()
                                .await
                                .unwrap()
                                .map(|entries| {
                                    assert!(entries.is_empty());
                                }),
                            2 => client
                                .paired_host_route_list()
                                .await
                                .unwrap()
                                .map(|entries| {
                                    assert!(entries.is_empty());
                                }),
                            _ => {
                                assert!(client.paired_host_list().await.unwrap().is_empty());
                                Some(())
                            }
                        };
                    assert_eq!(present.is_some(), supported || kind == 3);
                };
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
                    .await
                    .unwrap();
                assert!(!client.upgrade_requested.load(Ordering::SeqCst));
            }
        }
    }
}

#[tokio::test]
async fn lifecycle_negotiates_before_sending_on_the_same_connection() {
    for (advertised, handshake_capabilities) in [
        (None, false),
        (Some(false), false),
        (Some(true), false),
        (Some(false), true),
        (Some(true), true),
    ] {
        let root = tempfile::tempdir().expect("socket directory");
        let socket = root.path().join("lifecycle.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind peer");
        let peer = async {
            let (stream, _) = listener.accept().await.expect("connect");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("handshake");
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(&line).expect("handshake request"),
                DaemonRequest::Handshake { .. }
            ));
            let capabilities = if handshake_capabilities {
                if advertised == Some(true) {
                    vec![
                        ferryx_daemon::daemon::protocol::LANE_LIFECYCLE_CAPABILITY,
                        HANDSHAKE_FULL_CAPABILITIES_V1,
                    ]
                } else {
                    vec!["oldCapability", HANDSHAKE_FULL_CAPABILITIES_V1]
                }
            } else {
                Vec::new()
            };
            let handshake = json!({"type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": 1, "epoch": 1, "capabilities": capabilities});
            writer
                .write_all(format!("{handshake}\n").as_bytes())
                .await
                .expect("handshake reply");
            if !handshake_capabilities {
                line.clear();
                reader.read_line(&mut line).await.expect("capability query");
                assert!(matches!(
                    serde_json::from_str::<DaemonRequest>(&line).expect("query"),
                    DaemonRequest::GetCapabilities
                ));
                let response = match advertised {
                    None => DaemonResponse::Error {
                        message: "unknown request".into(),
                        code: None,
                        details: None,
                    },
                    Some(supports) => DaemonResponse::CapabilitiesOk {
                        capabilities: if supports {
                            vec![ferryx_daemon::daemon::protocol::LANE_LIFECYCLE_CAPABILITY.into()]
                        } else {
                            Vec::new()
                        },
                    },
                };
                let mut bytes = serde_json::to_vec(&response).expect("serialize capabilities");
                bytes.push(b'\n');
                writer.write_all(&bytes).await.expect("capability reply");
            }
            line.clear();
            let count = reader
                .read_line(&mut line)
                .await
                .expect("next request or EOF");
            if advertised == Some(true) {
                assert!(count > 0);
                assert!(
                    matches!(serde_json::from_str::<DaemonRequest>(&line).expect("lifecycle request"),
                    DaemonRequest::LaneLifecycle { operation, body, .. } if operation == "read" && body == json!({}))
                );
                let mut bytes = serde_json::to_vec(&DaemonResponse::LaneLifecycleOk {
                    status: 200,
                    value: json!({"sections": [], "revision": 0}),
                })
                .expect("serialize reply");
                bytes.push(b'\n');
                writer.write_all(&bytes).await.expect("lifecycle reply");
            } else {
                assert_eq!(
                    count, 0,
                    "predecessor must never deserialize an unknown operation"
                );
            }
        };
        let client = DaemonClient::new_with_socket(socket);
        let action = client.lane_lifecycle("read".into(), json!({}));
        let (_, result) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
                .await
                .expect("bounded event-driven exchange");
        assert_eq!(
            result.expect("negotiation").is_some(),
            advertised == Some(true)
        );
        assert!(!client.upgrade_requested.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn legacy_partial_handshake_capabilities_fall_back_to_get_capabilities() {
    use futures_util::FutureExt;
    let partial_handshake = vec![
        "sshPasswordV1".to_string(),
        LOCAL_SPLIT_LIFECYCLE_CAPABILITY.to_string(),
        "controlV1".to_string(),
    ];

    // 1. Paired host connection + optional paired-host list falls back once to GetCapabilities.
    {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("legacy-partial-paired.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let partial = partial_handshake.clone();
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let handshake: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
            let response = json!({
                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": 1, "epoch": 1, "capabilities": partial,
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();

            let query: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(query, DaemonRequest::GetCapabilities));
            let caps = DaemonResponse::CapabilitiesOk {
                capabilities: vec![
                    "pairedHostInventoryV1".into(),
                    ferryx_paired_host_runtime::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY
                        .into(),
                ],
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&caps).unwrap()).as_bytes())
                .await
                .unwrap();

            let list_req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                list_req,
                DaemonRequest::PairedHostReachabilityList
            ));
            let list_resp = DaemonResponse::PairedHostReachabilityListOk {
                entries: Vec::new(),
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&list_resp).unwrap()).as_bytes())
                .await
                .unwrap();

            assert!(
                lines.next_line().await.unwrap().is_none(),
                "no second GetCapabilities or extra requests"
            );
            assert!(
                listener.accept().now_or_never().is_none(),
                "only one connection"
            );
        };
        let client = DaemonClient::new_with_socket(socket);
        let action = async {
            let entries = client.paired_host_reachability_list().await.unwrap();
            assert_eq!(entries, Some(Vec::new()));
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    }

    // 2. negotiated_optional_request (lane_lifecycle) falls back to GetCapabilities on partial handshake.
    {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("legacy-partial-lane.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let partial = partial_handshake;
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let handshake: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
            let response = json!({
                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": 1, "epoch": 1, "capabilities": partial,
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();

            let query: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(query, DaemonRequest::GetCapabilities));
            let caps = DaemonResponse::CapabilitiesOk {
                capabilities: vec![
                    ferryx_daemon::daemon::protocol::LANE_LIFECYCLE_CAPABILITY.into()
                ],
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&caps).unwrap()).as_bytes())
                .await
                .unwrap();

            let lane_req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                lane_req,
                DaemonRequest::LaneLifecycle { operation, body, .. } if operation == "read" && body == json!({})
            ));
            let lane_resp = DaemonResponse::LaneLifecycleOk {
                status: 200,
                value: json!({"sections": [], "revision": 0}),
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&lane_resp).unwrap()).as_bytes())
                .await
                .unwrap();

            assert!(
                lines.next_line().await.unwrap().is_none(),
                "no extra requests"
            );
            assert!(
                listener.accept().now_or_never().is_none(),
                "only one connection"
            );
        };
        let client = DaemonClient::new_with_socket(socket);
        let action = async {
            let resp = client
                .lane_lifecycle("read".into(), json!({}))
                .await
                .unwrap();
            assert!(matches!(
                resp,
                Some(DaemonResponse::LaneLifecycleOk { status: 200, .. })
            ));
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn daemon_client_respects_supervisor_bots_v1_capability() {
    for has_bots_cap in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("bots-cap.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let seen_wires = Arc::new(parking_lot::Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_clone = Arc::clone(&seen_wires);

        let peer = tokio::spawn(async move {
            let mut accepted = 0usize;
            let max_conns = if has_bots_cap { 2 } else { 3 };
            while accepted < max_conns {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                accepted += 1;
                let seen_inner = Arc::clone(&seen_clone);
                tokio::spawn(async move {
                    let (read_half, mut writer) = tokio::io::split(stream);
                    let mut lines = BufReader::new(read_half).lines();
                    while let Ok(Some(raw)) = lines.next_line().await {
                        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                        let req: DaemonRequest = serde_json::from_value(val.clone()).unwrap();
                        match req {
                            DaemonRequest::Handshake { .. } => {
                                let mut caps = vec![HANDSHAKE_FULL_CAPABILITIES_V1];
                                if has_bots_cap {
                                    caps.push(
                                        ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY,
                                    );
                                }
                                let resp = json!({
                                    "type": "handshakeOk",
                                    "version": DAEMON_PROTOCOL_VERSION,
                                    "pid": 1,
                                    "epoch": 1,
                                    "capabilities": caps,
                                });
                                writer
                                    .write_all(format!("{resp}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            DaemonRequest::SupervisorSnapshot { .. } => {
                                seen_inner.lock().push(val);
                                let resp = json!({
                                    "type": "supervisorSnapshotOk",
                                    "snapshot": {},
                                });
                                writer
                                    .write_all(format!("{resp}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            other => panic!("unexpected request: {other:?}"),
                        }
                    }
                });
            }
        });

        let client = DaemonClient::new_with_socket(socket);
        let resp = client
            .send_request(DaemonRequest::SupervisorSnapshot {
                supervisor_id: Some("default".into()),
            })
            .await
            .unwrap();
        assert!(matches!(resp, DaemonResponse::SupervisorSnapshotOk { .. }));

        let work_res = client
            .send_request(DaemonRequest::SupervisorSnapshot {
                supervisor_id: Some("work".into()),
            })
            .await;
        if has_bots_cap {
            assert!(matches!(
                work_res.unwrap(),
                DaemonResponse::SupervisorSnapshotOk { .. }
            ));
            let wires = seen_wires.lock().clone();
            assert_eq!(wires.len(), 2);
            assert_eq!(wires[0]["supervisorId"], "default");
            assert_eq!(wires[1]["supervisorId"], "work");
        } else {
            let err = work_res.unwrap_err();
            assert_eq!(
                err.code,
                ferryx_foundation::ipc_error::IpcErrorCode::Custom(
                    "SUPERVISOR_DAEMON_TOO_OLD".into()
                )
            );
            let wires = seen_wires.lock().clone();
            assert_eq!(wires.len(), 1, "work request never hit the wire");
            assert!(
                wires[0].get("supervisorId").is_none(),
                "default supervisorId omitted for legacy daemon: {:?}",
                wires[0]
            );
        }
        peer.abort();
    }
}

#[tokio::test]
async fn session_summaries_reconnects_once_on_stale_cached_connection() {
    let expected = vec![SessionSummaryEntry {
        session_id: "reconnected".into(),
        cwd: Some("/workspace".into()),
        running: true,
        daemon_epoch: Some("55".into()),
        incarnation: Some("inc-2".into()),
        target_epoch: None,
        role_pane: None,
        continuity: None,
    }];

    for new_daemon_capable in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("stale-summaries.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = DaemonClient::new_with_socket(socket);
        let (pong_done_tx, pong_done_rx) = tokio::sync::oneshot::channel::<()>();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();

        let peer = async {
            // Connection #1: warm the pool, then close it so the cached connection is dead.
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(req, DaemonRequest::Handshake { .. }));
            let handshake = json!({
                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(), "epoch": 1,
                "capabilities": [LIST_SESSION_SUMMARIES_CAPABILITY, HANDSHAKE_FULL_CAPABILITIES_V1],
            });
            writer
                .write_all(format!("{handshake}\n").as_bytes())
                .await
                .unwrap();
            let req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(req, DaemonRequest::Ping));
            writer
                .write_all(
                    format!(
                        "{}\n",
                        serde_json::to_string(&DaemonResponse::Pong).unwrap()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let _ = pong_done_rx.await;
            drop(lines);
            drop(writer);
            let _ = closed_tx.send(());

            // Connection #2: fresh connection after stale reconnect.
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(req, DaemonRequest::Handshake { .. }));
            let caps = if new_daemon_capable {
                vec![
                    LIST_SESSION_SUMMARIES_CAPABILITY,
                    HANDSHAKE_FULL_CAPABILITIES_V1,
                ]
            } else {
                vec!["oldCapability", HANDSHAKE_FULL_CAPABILITIES_V1]
            };
            let handshake = json!({
                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(), "epoch": 55, "capabilities": caps,
            });
            writer
                .write_all(format!("{handshake}\n").as_bytes())
                .await
                .unwrap();
            let req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let response = if new_daemon_capable {
                assert!(matches!(req, DaemonRequest::ListSessionSummaries));
                DaemonResponse::ListSessionSummariesOk {
                    epoch: 55,
                    completeness: Completeness::Partial,
                    sessions: expected.clone(),
                }
            } else {
                assert!(
                    matches!(req, DaemonRequest::Ping),
                    "incapable reconnected daemon must not receive ListSessionSummaries"
                );
                DaemonResponse::Pong
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes())
                .await
                .unwrap();
            assert!(lines.next_line().await.unwrap().is_none());
        };

        let action = async {
            assert!(matches!(
                client.send_request(DaemonRequest::Ping).await.unwrap(),
                DaemonResponse::Pong
            ));
            let _ = pong_done_tx.send(());
            let _ = closed_rx.await;

            let summaries = client.list_session_summaries().await.unwrap();
            if new_daemon_capable {
                let summaries = summaries.expect("summaries");
                assert_eq!(summaries.completeness, Completeness::Partial);
                assert_eq!(summaries.sessions, expected);
                assert_eq!(*client.epoch.read(), Some(55));
            } else {
                assert_eq!(summaries, None);
                assert!(matches!(
                    client.send_request(DaemonRequest::Ping).await.unwrap(),
                    DaemonResponse::Pong
                ));
            }
            drop(client.connection.lock().await.take());
        };

        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    }
}

/// A predecessor advertises `agentPromptV1` and still cannot decode the ambiguous-resolve
/// request: that older name must never stand in for the new capability. The unsupported peer
/// receives no enum frame at all, and the caller learns a typed refusal.
#[tokio::test]
async fn ambiguous_prompt_resolve_negotiates_its_own_capability_and_never_sends_to_a_predecessor() {
    for (advertised, supported) in [
        (vec!["agentPromptV1"], false),
        (vec!["agentPromptV1", "agentPromptResolveAmbiguousV1"], true),
    ] {
        let root = tempfile::tempdir().expect("socket directory");
        let socket = root.path().join("ambiguous.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind peer");
        let peer = async {
            let (stream, _) = listener.accept().await.expect("connect");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("handshake");
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(&line).expect("handshake request"),
                DaemonRequest::Handshake { .. }
            ));
            writer.write_all(format!("{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n").as_bytes()).await.expect("handshake reply");
            line.clear();
            reader.read_line(&mut line).await.expect("capability query");
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(&line).expect("query"),
                DaemonRequest::GetCapabilities
            ));
            let response = DaemonResponse::CapabilitiesOk {
                capabilities: advertised.iter().map(|name| (*name).to_string()).collect(),
            };
            let mut bytes = serde_json::to_vec(&response).expect("serialize capabilities");
            bytes.push(b'\n');
            writer.write_all(&bytes).await.expect("capability reply");
            line.clear();
            let count = reader
                .read_line(&mut line)
                .await
                .expect("next request or EOF");
            if supported {
                assert!(count > 0, "the supporting peer must receive the request");
                assert!(
                    matches!(serde_json::from_str::<DaemonRequest>(&line).expect("resolve request"),
                    DaemonRequest::AgentPromptResolveAmbiguous { session_id, prompt_id, screen_revision }
                        if session_id == "s-1" && prompt_id == "p-1" && screen_revision == "rev-1")
                );
                let mut bytes = serde_json::to_vec(&DaemonResponse::AgentPromptResolveAmbiguousOk)
                    .expect("serialize reply");
                bytes.push(b'\n');
                writer.write_all(&bytes).await.expect("resolve reply");
            } else {
                assert_eq!(
                    count, 0,
                    "a predecessor advertising agentPromptV1 must never receive the enum frame"
                );
            }
        };
        let client = DaemonClient::new_with_socket(socket);
        let action =
            client.agent_prompt_resolve_ambiguous("s-1".into(), "p-1".into(), "rev-1".into());
        let (_, result) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
                .await
                .expect("bounded event-driven exchange");
        match result {
            Ok(()) => assert!(supported, "only the supporting peer resolves the prompt"),
            Err(error) => {
                assert!(
                    !supported,
                    "the supporting peer must not be refused: {error:?}"
                );
                assert_eq!(error.code, IpcErrorCode::UnsupportedCapability);
            }
        }
        assert!(!client.upgrade_requested.load(Ordering::SeqCst));
    }
}

/// A daemon older than the pane-chat forwards cannot decode them: it receives no frame, and
/// the caller gets a refusal named by its cause instead of `Malformed request`.
#[tokio::test]
async fn a_pane_chat_forward_is_never_sent_to_a_daemon_that_predates_it() {
    let root = tempfile::tempdir().expect("socket directory");
    let socket = root.path().join("pane-chat.sock");
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind peer");
    let peer = async {
        let (stream, _) = listener.accept().await.expect("connect");
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("handshake");
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&line).expect("handshake request"),
            DaemonRequest::Handshake { .. }
        ));
        writer.write_all(format!("{{\"type\":\"handshakeOk\",\"version\":{DAEMON_PROTOCOL_VERSION},\"pid\":1,\"epoch\":1}}\n").as_bytes()).await.expect("handshake reply");
        line.clear();
        reader.read_line(&mut line).await.expect("capability query");
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&line).expect("query"),
            DaemonRequest::GetCapabilities
        ));
        let response = DaemonResponse::CapabilitiesOk {
            capabilities: vec!["agentPromptV1".to_string()],
        };
        let mut bytes = serde_json::to_vec(&response).expect("serialize capabilities");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("capability reply");
        line.clear();
        let count = reader
            .read_line(&mut line)
            .await
            .expect("next request or EOF");
        assert_eq!(count, 0, "an older daemon must never receive the forward");
    };
    let client = DaemonClient::new_with_socket(socket);
    let action = client.send_pane_chat_forward(DaemonRequest::ReferenceChatFile {
        session_id: "daemon-session:abc".into(),
        op: ferryx_daemon::daemon::protocol::ReferenceChatFileOp::Remove {
            attachment_id: "att-1".into(),
        },
    });
    let (_, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .expect("bounded event-driven exchange");
    let error = result.expect_err("an older daemon is refused before the forward");
    assert_eq!(error.code, IpcErrorCode::DaemonUpgradeRequired);
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("cause"))
            .and_then(serde_json::Value::as_str),
        Some(LOCAL_DAEMON_TOO_OLD_CAUSE)
    );
    assert!(!client.upgrade_requested.load(Ordering::SeqCst));
}

#[tokio::test]
async fn old_daemon_unknown_capability_never_receives_upgrade_or_secret() {
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let peer = async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&line).unwrap(),
            DaemonRequest::Handshake { .. }
        ));
        writer.write_all(format!("{{\"type\":\"handshakeOk\",\"version\":{},\"pid\":1,\"epoch\":1,\"daemonVersion\":\"old\"}}\n", DAEMON_PROTOCOL_VERSION).as_bytes()).await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&line).unwrap(),
            DaemonRequest::GetCapabilities
        ));
        writer
            .write_all(b"{\"type\":\"error\",\"message\":\"unknown request\"}\n")
            .await
            .unwrap();
        line.clear();
        assert_eq!(
            reader.read_line(&mut line).await.unwrap(),
            0,
            "client sent request after capability refusal"
        );
    };
    let client = DaemonClient::new_with_socket(socket);
    let action =
        client.paired_host_redeem_grant(ferryx_paired_host_runtime::service::RedeemGrantRequest {
            relay_origin: "https://relay.example".into(),
            machine_id: "machine".into(),
            display_label: "host".into(),
            pairing_token: ferryx_paired_host_runtime::service::Secret("private-grant".into()),
            machine_attach_public_key: "key".into(),
            enrollment_epoch: String::new(),
            account_session_token: ferryx_paired_host_runtime::service::Secret(
                "private-session".into(),
            ),
        });
    let (_, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    assert_eq!(result.unwrap_err().code, "PAIRED_HOST_UNAVAILABLE");
    assert!(!client.upgrade_requested.load(Ordering::SeqCst));
    let path = root.path().to_owned();
    root.close().unwrap();
    eprintln!(
        "A13 old_daemon_unavailable=true no_upgrade=true no_secret_sent=true cleanup={}",
        !path.exists()
    );
}

#[tokio::test]
async fn update_desktop_presence_uses_new_request_and_falls_back_on_legacy_daemon() {
    for legacy in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("presence.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = DaemonClient::new_with_socket(socket);
        let peer = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let handshake: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(handshake, DaemonRequest::Handshake { .. }));
            let ok = json!({
                "type": "handshakeOk", "version": DAEMON_PROTOCOL_VERSION,
                "pid": 1, "epoch": 1, "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
            });
            writer
                .write_all(format!("{ok}\n").as_bytes())
                .await
                .unwrap();

            let req: DaemonRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert!(matches!(req, DaemonRequest::UpdateDesktopPresence { .. }));
            if !legacy {
                writer
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::to_string(&DaemonResponse::UpdateDesktopPresenceOk)
                                .unwrap()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            } else {
                writer
                    .write_all(b"{\"type\":\"error\",\"message\":\"Malformed request\"}\n")
                    .await
                    .unwrap();
                let fallback: DaemonRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(matches!(
                    fallback,
                    DaemonRequest::RemoteSetWindowFocused { focused: true }
                ));
                writer
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::to_string(&DaemonResponse::RemoteSetWindowFocusedOk)
                                .unwrap()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        };
        let mut windows = ferryx_notify::DesktopPresenceMap::new();
        windows.set_focus("main", true, 100);
        let action = client.update_desktop_presence(
            ferryx_daemon::daemon::protocol::DesktopPresenceUpdate {
                any_focused: true,
                active_recently: true,
                observed_session: Some("local:s1".into()),
                windows,
                privacy_silence: false,
            },
        );
        let (_, res) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
                .await
                .unwrap();
        res.expect("update_desktop_presence should succeed");
    }
}

#[tokio::test]
async fn paired_host_operation_transfers_full_32kib_paste_upload_chunk_over_uds() {
    use base64::Engine as _;
    use ferryx_daemon::remote::machine_protocol as m;
    use ferryx_paired_host_runtime::client::{
        Operation, OperationRequest, OperationResponse, OperationResult,
    };
    use ferryx_paired_host_runtime::upload::UPLOAD_CHUNK_BYTES;

    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("paired-upload.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let raw_chunk = vec![0xABu8; UPLOAD_CHUNK_BYTES];
    let encoded_chunk = base64::engine::general_purpose::STANDARD.encode(&raw_chunk);
    let expected_len = encoded_chunk.len();
    assert!(
        expected_len > 32 * 1024,
        "full 32 KiB base64 chunk must exceed the old 32 KiB frame cap"
    );

    let peer = async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonRequest>(&line).unwrap(),
            DaemonRequest::Handshake { .. }
        ));
        let hs = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: 1,
            epoch: 1,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: Some("test".into()),
            capabilities: vec!["pairedHostInventoryV1".into(), "pairedDaemonProxyV1".into()],
            admission_time_unix_ms: None,
        };
        let mut hs_bytes = serde_json::to_vec(&hs).unwrap();
        hs_bytes.push(b'\n');
        writer.write_all(&hs_bytes).await.unwrap();
        writer.flush().await.unwrap();

        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let received = serde_json::from_str::<DaemonRequest>(&line).unwrap();
        let DaemonRequest::PairedHostOperation { request } = received else {
            panic!("expected PairedHostOperation");
        };
        let Operation::PasteUploadChunk { request: chunk } = request.operation else {
            panic!("expected PasteUploadChunk");
        };
        assert_eq!(chunk.chunk_index, 2);
        assert_eq!(chunk.data.len(), expected_len);

        let reply = DaemonResponse::PairedHostOperationOk {
            response: OperationResponse {
                host_id: request.host_id,
                generation: request.generation,
                result: OperationResult::PasteUploadChunk(m::PasteUploadChunkResult {
                    remote_path: None,
                    chunk_index: 2,
                }),
            },
        };
        let mut reply_bytes = serde_json::to_vec(&reply).unwrap();
        reply_bytes.push(b'\n');
        writer.write_all(&reply_bytes).await.unwrap();
        writer.flush().await.unwrap();
    };

    let client = DaemonClient::new_with_socket(socket);
    let action = client.paired_host_operation(OperationRequest {
        host_id: "https://relay.example/host/m1".into(),
        generation: ferryx_foundation::scoped_contracts::Epoch(1),
        operation: Operation::PasteUploadChunk {
            request: m::PasteUploadChunkRequest {
                request_id: "00000000-0000-4000-8000-000000000002".into(),
                upload_id: "upload-1".into(),
                file_name: "clipboard.png".into(),
                chunk_index: 2,
                total_chunks: 4,
                data: encoded_chunk.clone(),
                offset: Some((2 * UPLOAD_CHUNK_BYTES) as u64),
                total_bytes: Some((4 * UPLOAD_CHUNK_BYTES) as u64),
            },
        },
    });

    let (_, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    let response = result.expect("32 KiB raw paste chunk (~44 KiB JSON) must cross UDS");
    match response.result {
        OperationResult::PasteUploadChunk(ack) => {
            assert_eq!(ack.chunk_index, 2);
            assert_eq!(ack.remote_path, None);
        }
        other => panic!("unexpected operation result: {other:?}"),
    }
}

#[tokio::test]
async fn paired_host_operation_accepts_response_above_1mib_up_to_2mib() {
    use ferryx_paired_host_runtime::client::{
        Operation, OperationRequest, OperationResponse, OperationResult,
    };

    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("paired-large-resp.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let big_payload = "x".repeat(1200 * 1024);

    let peer = {
        let big_payload = big_payload.clone();
        async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let hs = DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                pid: 1,
                epoch: 1,
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: Some("test".into()),
                capabilities: vec!["pairedHostInventoryV1".into(), "pairedDaemonProxyV1".into()],
                admission_time_unix_ms: None,
            };
            let mut hs_bytes = serde_json::to_vec(&hs).unwrap();
            hs_bytes.push(b'\n');
            writer.write_all(&hs_bytes).await.unwrap();
            writer.flush().await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let reply = DaemonResponse::PairedHostOperationOk {
                response: OperationResponse {
                    host_id: "https://relay.example/host/m1".into(),
                    generation: ferryx_foundation::scoped_contracts::Epoch(1),
                    result: OperationResult::Supervisor(serde_json::json!({ "blob": big_payload })),
                },
            };
            let mut reply_bytes = serde_json::to_vec(&reply).unwrap();
            reply_bytes.push(b'\n');
            assert!(reply_bytes.len() > 1024 * 1024);
            writer.write_all(&reply_bytes).await.unwrap();
            writer.flush().await.unwrap();
        }
    };

    let client = DaemonClient::new_with_socket(socket);
    let action = client.paired_host_operation(OperationRequest {
        host_id: "https://relay.example/host/m1".into(),
        generation: ferryx_foundation::scoped_contracts::Epoch(1),
        operation: Operation::SupervisorPeerMemorySync {
            exchange: serde_json::json!({ "page": 1 }),
        },
    });
    let (_, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    let response = result.expect(">1 MiB paired response must decode within 2 MiB limit");
    match response.result {
        OperationResult::Supervisor(value) => {
            assert_eq!(
                value["blob"].as_str().map(str::len),
                Some(big_payload.len())
            );
        }
        other => panic!("unexpected operation result: {other:?}"),
    }
}

#[tokio::test]
async fn paired_host_operation_oversized_request_returns_non_ambiguous_payload_too_large() {
    use ferryx_daemon::remote::machine_protocol as m;
    use ferryx_paired_host_runtime::client::{Operation, OperationRequest};
    use ferryx_paired_host_runtime::upload::is_retryable_client_error;

    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("paired-oversized.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let peer = async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let hs = DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid: 1,
            epoch: 1,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: Some("test".into()),
            capabilities: vec!["pairedHostInventoryV1".into(), "pairedDaemonProxyV1".into()],
            admission_time_unix_ms: None,
        };
        let mut hs_bytes = serde_json::to_vec(&hs).unwrap();
        hs_bytes.push(b'\n');
        writer.write_all(&hs_bytes).await.unwrap();
        writer.flush().await.unwrap();

        line.clear();
        assert_eq!(
            reader.read_line(&mut line).await.unwrap(),
            0,
            "oversized request must be rejected before writing to the daemon socket"
        );
    };

    let client = DaemonClient::new_with_socket(socket);
    let oversized = "A".repeat(DaemonClient::PAIRED_HOST_REQUEST_LIMIT + 1024);
    let action = client.paired_host_operation(OperationRequest {
        host_id: "https://relay.example/host/m1".into(),
        generation: ferryx_foundation::scoped_contracts::Epoch(1),
        operation: Operation::PasteUploadChunk {
            request: m::PasteUploadChunkRequest {
                request_id: "00000000-0000-4000-8000-000000000003".into(),
                upload_id: "upload-1".into(),
                file_name: "huge.png".into(),
                chunk_index: 0,
                total_chunks: 1,
                data: oversized,
                offset: Some(0),
                total_bytes: None,
            },
        },
    });
    let (_, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, action) })
            .await
            .unwrap();
    let err = result.unwrap_err();
    assert_eq!(err.code, "PAYLOAD_TOO_LARGE");
    assert!(
        !err.ambiguous,
        "unsent request must never be marked ambiguous"
    );
    assert!(
        !is_retryable_client_error(&err),
        "unsent oversized payload must not be retried"
    );
}
