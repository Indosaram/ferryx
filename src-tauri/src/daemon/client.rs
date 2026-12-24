// allow: SIZE_OK — Daemon client UDS connection management, retries, and streaming channels
use crate::daemon::owner_admission;
use crate::daemon::protocol::restore_segmented_history;
use crate::daemon::protocol::{
    DaemonRemoteEvent, DaemonRemoteStatus, DaemonRequest, DaemonResponse, DaemonSessionDetails,
    DaemonStreamMessage, SessionSummaryEntry, TerminalStartup, DAEMON_PROTOCOL_VERSION,
    HANDSHAKE_FULL_CAPABILITIES_V1, LIST_SESSION_SUMMARIES_CAPABILITY,
};
use crate::daemon::protocol::{
    LocalSplitEnvelope, PreparedLocalSplit, SplitDelivery, SplitIdentity, SplitOperationResult,
    LOCAL_SPLIT_LIFECYCLE_CAPABILITY, LOCAL_SPLIT_VALIDITY_MS,
};
use crate::daemon::server::{get_socket_path, validate_runtime_socket_path};
use crate::ipc::{IpcError, IpcErrorCode};
use crate::remote::auth::{DeviceInfo, DevicePermission};
use crate::remote::protocol::RemoteActiveDesktopSelection;
use crate::remote::state::RemoteGatewayConfig;
use crate::session::PersistedWorkspaceSession;
use crate::terminal::output_hub::ReplayGap;
use crate::terminal::TerminalSignal;
use bytes::Bytes;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(not(unix))]
use tokio::net::TcpStream as DaemonStream;
#[cfg(unix)]
use tokio::net::UnixStream as DaemonStream;
use tokio::sync::mpsc;
use tokio::sync::Mutex;

use crate::daemon::protocol::{
    TunnelForgetHostRequest, TunnelForgetHostResponse, TunnelInvalidateHostRequest,
    TunnelInvalidateHostResponse, TunnelListResponse, TunnelSpecsResetResponse,
    TunnelSpecsSaveRequest, TunnelSpecsSaveResponse, TunnelStartRequest, TunnelStartResponse,
    TunnelStopRequest, TunnelStopResponse,
};

const DAEMON_READY_TOKEN: &str = "FERRYX_DAEMON_READY";

#[cfg(all(test, unix))]
mod paired_host_compatibility_tests {
    use super::*;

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
            },
            SessionSummaryEntry {
                session_id: "legacy".into(),
                cwd: None,
                running: false,
                daemon_epoch: None,
                incarnation: None,
                target_epoch: None,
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
                    .write_all(
                        format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                    )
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
                    assert_eq!(summaries.as_ref(), Some(&expected));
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
                        0 => crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY,
                        1 => crate::paired_host::platform_view::PAIRED_HOST_PLATFORM_CAPABILITY,
                        2 => crate::paired_host::route_view::PAIRED_HOST_ROUTE_CAPABILITY,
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
                            serde_json::from_str(&lines.next_line().await.unwrap().unwrap())
                                .unwrap();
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
                        let present = match kind {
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
                    tokio::time::timeout(Duration::from_secs(5), async {
                        tokio::join!(peer, action)
                    })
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
                            crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY,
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
                                vec![crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY.into()]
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
            "machinePairingV1".to_string(),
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
                        crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY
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
                    .write_all(
                        format!("{}\n", serde_json::to_string(&list_resp).unwrap()).as_bytes(),
                    )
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
                    capabilities: vec![crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY.into()],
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
                    .write_all(
                        format!("{}\n", serde_json::to_string(&lane_resp).unwrap()).as_bytes(),
                    )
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
                                            crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY,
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
                    crate::ipc::error::IpcErrorCode::Custom("SUPERVISOR_DAEMON_TOO_OLD".into())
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
                    .write_all(
                        format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                    )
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
                    assert_eq!(summaries.as_ref(), Some(&expected));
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
    async fn ambiguous_prompt_resolve_negotiates_its_own_capability_and_never_sends_to_a_predecessor(
    ) {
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
                    let mut bytes =
                        serde_json::to_vec(&DaemonResponse::AgentPromptResolveAmbiguousOk)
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
            op: crate::daemon::protocol::ReferenceChatFileOp::Remove {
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
        let action = client.paired_host_pair(crate::paired_host::service::PairRequest {
            relay_origin: "https://relay.example".into(),
            pin: crate::paired_host::service::Secret("private-pin".into()),
            display_label: "host".into(),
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
    async fn paired_host_operation_transfers_full_32kib_paste_upload_chunk_over_uds() {
        use crate::paired_host::client::{
            Operation, OperationRequest, OperationResponse, OperationResult,
        };
        use crate::paired_host::upload::UPLOAD_CHUNK_BYTES;
        use crate::remote::machine_protocol as m;
        use base64::Engine as _;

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
            generation: crate::scoped_contracts::Epoch(1),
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
        use crate::paired_host::client::{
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
                    capabilities: vec![
                        "pairedHostInventoryV1".into(),
                        "pairedDaemonProxyV1".into(),
                    ],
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
                        generation: crate::scoped_contracts::Epoch(1),
                        result: OperationResult::Supervisor(
                            serde_json::json!({ "blob": big_payload }),
                        ),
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
            generation: crate::scoped_contracts::Epoch(1),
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
        use crate::paired_host::client::{Operation, OperationRequest};
        use crate::paired_host::upload::is_retryable_client_error;
        use crate::remote::machine_protocol as m;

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
            generation: crate::scoped_contracts::Epoch(1),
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
}

#[cfg(test)]
mod transport_pair_tests {
    use super::*;

    #[test]
    fn an_absent_or_empty_token_is_not_a_credential() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("daemon.token");
        // Nothing published yet: a reader must treat the pair as incomplete, never as a credential
        // it can present.
        assert_eq!(read_transport_token_at(&token_path), None);
        fs::write(&token_path, "   \n").unwrap();
        assert_eq!(read_transport_token_at(&token_path), None);
        fs::write(&token_path, " 9Zq3r8Tf2kLp\n").unwrap();
        assert_eq!(
            read_transport_token_at(&token_path).as_deref(),
            Some("9Zq3r8Tf2kLp")
        );
    }

    #[test]
    fn a_rejected_credential_is_reread_and_no_other_error_is() {
        // The daemon's rejection of the credential is the straddled pair: the token was published
        // by one boot and the port by another, so the pair is re-read rather than reported. The
        // error code callers see is unchanged.
        let rejected = handshake_error_for_response(
            "Daemon connection rejected: transport token missing or invalid".into(),
            Some("TRANSPORT_UNAUTHORIZED"),
        );
        assert!(transport_pair_is_stale(&rejected));
        assert_eq!(rejected.code, IpcErrorCode::InternalError);

        // A credential that was not on disk is the same condition, reached without a daemon
        // round-trip.
        assert!(transport_pair_is_stale(&transport_pair_stale_error(
            "daemon transport token was not published when its port was read"
        )));

        for unrelated in [
            handshake_error_for_response("boom".into(), Some("INTERNAL_ERROR")),
            handshake_error_for_response("boom".into(), None),
            IpcError::new(IpcErrorCode::IoError, "unrelated")
                .with_details(serde_json::json!({ "type": "ambiguousDelivery" })),
        ] {
            assert!(
                !transport_pair_is_stale(&unrelated),
                "an error that is not a rejected credential must never be retried as one"
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonSpawnResult {
    pub session_id: String,
    pub epoch: u64,
    pub session: DaemonSessionDetails,
}
// The first launch of a freshly installed bundle pays Gatekeeper/XProtect signature
// validation before the daemon can emit its readiness token, which regularly exceeds a
// few seconds on a cold cache. A daemon that genuinely fails to start closes stdout and is
// reported immediately by wait_for_daemon_ready, so this budget only bounds a live but slow
// start; it never delays a real failure.
pub(crate) const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(30);

fn admission_error(error: owner_admission::AdmissionError) -> IpcError {
    match error {
        owner_admission::AdmissionError::Busy(message) => {
            IpcError::new(IpcErrorCode::DaemonBusy, message)
        }
        owner_admission::AdmissionError::Io(message) => {
            IpcError::new(IpcErrorCode::InternalError, message)
        }
    }
}

/// QA receipt (`<barrier>/daemon-client-busy.receipt.jsonl`) written by the client when it
/// reports DAEMON_BUSY, so a runner observes the typed outcome instead of log prose.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
pub(crate) const DAEMON_CLIENT_BUSY_RECEIPT: &str = "daemon-client-busy";

/// Classifies the owner after an accepted connection answered no handshake frame in time. An
/// Alive or Unknown owner is busy, never replaced; only an Absent owner keeps the I/O error.
async fn classify_silent_handshake(socket_path: &Path) -> IpcError {
    let paths = owner_admission::AdmissionPaths::for_endpoint(socket_path);
    let state = crate::ipc::run_blocking(move || {
        Ok(owner_admission::classify_owner(
            &owner_admission::RuntimeProbe { paths: &paths },
        ))
    })
    .await;
    match state {
        Ok(owner_admission::OwnerState::Absent) => {
            IpcError::new(IpcErrorCode::IoError, "Handshake timed out")
        }
        Ok(state) => daemon_busy(
            format!("A daemon owner exists but did not answer the handshake in time ({state:?})"),
            "handshakeSilent",
            &state,
        ),
        Err(error) => error,
    }
}

/// The one DAEMON_BUSY shape for a live or unidentifiable owner that did not answer.
fn daemon_busy(message: String, cause: &str, state: &owner_admission::OwnerState) -> IpcError {
    tracing::warn!(code = "DAEMON_BUSY", cause, ?state, "{message}");
    IpcError::new(IpcErrorCode::DaemonBusy, message).with_details(json!({
        "type": "daemonOwnerBusy",
        "cause": cause,
        "ownerState": format!("{state:?}"),
    }))
}

/// The receipt line for one DAEMON_BUSY outcome: the code the caller receives and its details.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
fn daemon_busy_settlement(error: &IpcError) -> serde_json::Value {
    json!({
        "name": DAEMON_CLIENT_BUSY_RECEIPT,
        "code": error.code.to_string(),
        "details": error.details,
    })
}

/// Appends the receipt through `channel`, correlated to the armed listener stall when there is one.
#[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
fn record_daemon_busy(channel: &crate::ipc::qa_barrier::QaBarrierChannel, error: &IpcError) {
    let operation_id =
        crate::ipc::qa_barrier::pending_listener_stall(channel.dir(), channel.run_id())
            .map(|spec| spec.operation_id)
            .or_else(|| channel.operation_id())
            .unwrap_or_default();
    channel.append_receipt(
        DAEMON_CLIENT_BUSY_RECEIPT,
        &operation_id,
        daemon_busy_settlement(error),
    );
}

/// Message of the HostUnavailable error an existing-only client returns when no daemon owns the
/// endpoint (as opposed to one that exists but did not answer).
pub const EXISTING_ONLY_NO_DAEMON_MESSAGE: &str = "No daemon is running on this machine";

/// Code of the paired-host error an existing-only client returns when no daemon owns the
/// endpoint.
pub const DAEMON_NOT_RUNNING: &str = "DAEMON_NOT_RUNNING";

/// Message of the HostUnavailable error an existing-only client returns when a daemon endpoint
/// exists but cannot be reached (untrusted socket, or access refused).
const EXISTING_ONLY_UNREACHABLE_MESSAGE: &str =
    "A daemon endpoint exists on this machine but could not be reached";

/// An existing-only client found a daemon speaking another protocol and leaves it alone.
fn existing_only_mismatch() -> IpcError {
    IpcError::new(
        IpcErrorCode::DaemonUpdatePending,
        "The running daemon speaks another protocol version",
    )
}

/// QA builds: records a DAEMON_BUSY outcome for the runner; every other error and build is a no-op.
async fn report_daemon_busy(error: &IpcError) {
    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    if error.code == IpcErrorCode::DaemonBusy {
        let error = error.clone();
        let _ = crate::ipc::run_blocking(move || {
            match crate::ipc::qa_barrier::active_channel() {
                Some(channel) => record_daemon_busy(&channel, &error),
                None => {
                    if let Ok(channel) = crate::ipc::qa_barrier::QaBarrierChannel::from_env() {
                        record_daemon_busy(&channel, &error);
                    }
                }
            }
            Ok(())
        })
        .await;
    }
    #[cfg(not(all(feature = "local-split-qa", feature = "native-terminal")))]
    let _ = error;
}

async fn wait_for_daemon_ready<R>(reader: R, timeout: Duration) -> Result<(), IpcError>
where
    R: AsyncBufRead + Unpin,
{
    let mut lines = reader.lines();
    tokio::time::timeout(timeout, async {
        while let Some(line) = lines.next_line().await.map_err(|error| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Failed to read daemon readiness output: {error}"),
            )
        })? {
            if line.trim() == DAEMON_READY_TOKEN {
                return Ok(());
            }
        }
        Err(IpcError::new(
            IpcErrorCode::InternalError,
            "Daemon process stdout closed before emitting readiness signal",
        ))
    })
    .await
    .map_err(|_| {
        IpcError::new(
            IpcErrorCode::InternalError,
            "Ferryx daemon startup timed out waiting for readiness signal",
        )
    })?
}

/// The pid of the daemon that answers on this machine's canonical endpoint, or `None` when no live
/// daemon owns it.
///
/// Read-only and side-effect free: it opens its own connection, handshakes, and drops it without
/// touching the upgrade path. A daemon that lost the instance-lock race uses this to tell "another
/// process already serves every session" - nothing left to do, exit cleanly - apart from "this
/// machine has no daemon", which is a real failure worth a non-zero exit and a supervisor restart.
#[cfg(unix)]
pub async fn endpoint_owner_pid() -> Option<u32> {
    endpoint_owner_pid_at(&crate::daemon::server::get_socket_path()).await
}

/// [`endpoint_owner_pid`] against an explicit socket path, so the probe is testable without a
/// process-wide socket location.
#[cfg(unix)]
pub async fn endpoint_owner_pid_at(socket_path: &Path) -> Option<u32> {
    let stream = tokio::net::UnixStream::connect(socket_path).await.ok()?;
    let (read_half, mut write_half) = stream.into_split();
    let mut json = serde_json::to_string(&DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: None,
    })
    .ok()?;
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.ok()?;
    write_half.flush().await.ok()?;

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .ok()?
        .ok()?;
    if read == 0 {
        return None;
    }
    match serde_json::from_str::<DaemonResponse>(&line) {
        Ok(DaemonResponse::HandshakeOk { pid, .. }) => Some(pid),
        _ => None,
    }
}

#[cfg(not(unix))]
pub async fn endpoint_owner_pid() -> Option<u32> {
    endpoint_owner_pid_at(&crate::daemon::server::get_socket_path()).await
}

/// [`endpoint_owner_pid`] against an explicit `daemon.port` path on Windows/non-Unix, using the
/// sibling `daemon.token` file for loopback handshake authentication.
#[cfg(not(unix))]
pub async fn endpoint_owner_pid_at(port_path: &Path) -> Option<u32> {
    let port_path = port_path.to_path_buf();
    let (port, token) = crate::ipc::run_blocking(move || {
        let endpoint = (|| {
            let port: u16 = fs::read_to_string(&port_path).ok()?.trim().parse().ok()?;
            let token = read_transport_token_for(&port_path)?;
            Some((port, token))
        })();
        Ok(endpoint)
    })
    .await
    .ok()??;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stream = tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let (read_half, mut write_half) = stream.into_split();
    let mut json = serde_json::to_string(&DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: Some(token),
    })
    .ok()?;
    json.push('\n');
    tokio::time::timeout(
        Duration::from_secs(2),
        write_half.write_all(json.as_bytes()),
    )
    .await
    .ok()?
    .ok()?;
    let _ = tokio::time::timeout(Duration::from_secs(2), write_half.flush()).await;

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .ok()?
        .ok()?;
    if read == 0 {
        return None;
    }
    match serde_json::from_str::<DaemonResponse>(&line) {
        Ok(DaemonResponse::HandshakeOk { pid, .. }) => Some(pid),
        _ => None,
    }
}

#[cfg(all(test, not(unix)))]
mod endpoint_owner_probe_windows_tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn a_live_windows_daemon_reports_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let port_path = dir.path().join("daemon.port");
        fs::write(&port_path, port.to_string()).unwrap();
        fs::write(dir.path().join("daemon.token"), "probe-tok").unwrap();

        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                DaemonRequest::Handshake { token, .. } => {
                    assert_eq!(token.as_deref(), Some("probe-tok"));
                }
                other => panic!("expected Handshake, got {other:?}"),
            }
            let mut reply = serde_json::to_string(&DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                pid: 4242,
                epoch: 7,
                binary_path: None,
                binary_mtime_ms: None,
                daemon_version: None,
                capabilities: Vec::new(),
                admission_time_unix_ms: None,
            })
            .unwrap();
            reply.push('\n');
            write.write_all(reply.as_bytes()).await.unwrap();
        });

        assert_eq!(endpoint_owner_pid_at(&port_path).await, Some(4242));
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn an_absent_windows_endpoint_owns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            endpoint_owner_pid_at(&dir.path().join("daemon.port")).await,
            None
        );
    }
}

#[cfg(all(test, unix))]
mod endpoint_owner_probe_tests {
    use super::*;
    use tokio::io::BufReader;

    fn handshake_reply(pid: u32) -> String {
        let mut reply = serde_json::to_string(&DaemonResponse::HandshakeOk {
            version: DAEMON_PROTOCOL_VERSION,
            pid,
            epoch: 7,
            binary_path: None,
            binary_mtime_ms: None,
            daemon_version: None,
            capabilities: Vec::new(),
            admission_time_unix_ms: None,
        })
        .unwrap();
        reply.push('\n');
        reply
    }

    #[tokio::test]
    async fn a_live_daemon_reports_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(&line).unwrap(),
                DaemonRequest::Handshake { .. }
            ));
            write
                .write_all(handshake_reply(4242).as_bytes())
                .await
                .unwrap();
        });

        assert_eq!(endpoint_owner_pid_at(&socket).await, Some(4242));
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn an_absent_or_unrelated_endpoint_owns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("nothing.sock");
        assert_eq!(endpoint_owner_pid_at(&absent).await, None);

        let socket = dir.path().join("unrelated.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let mut reply = serde_json::to_string(&DaemonResponse::Pong).unwrap();
            reply.push('\n');
            write.write_all(reply.as_bytes()).await.unwrap();
        });

        assert_eq!(endpoint_owner_pid_at(&socket).await, None);
        peer.await.unwrap();
    }
}
/// Reads a published transport token from `path`. An absent file, or one holding only whitespace,
/// is no credential at all: it is reported as absent so a reader treats the pair it is reading as
/// incomplete rather than presenting an empty token the daemon rejects.
#[cfg(any(not(unix), test))]
fn read_transport_token_at(path: &Path) -> Option<String> {
    let token = fs::read_to_string(path).ok()?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
}

/// Reads this boot's daemon transport token: the bearer credential the loopback transport
/// requires on the first frame before it dispatches a request. The daemon publishes the token
/// beside the port it binds, so a connection made before the daemon exists simply has none and
/// is rejected by the daemon exactly like a wrong one.
#[cfg(not(unix))]
pub(crate) fn read_transport_token() -> Option<String> {
    read_transport_token_at(&crate::daemon::server::get_transport_token_path())
}

/// Unix authenticates the transport by socket ownership and mode, so it presents no token and
/// touches no file.
#[cfg(unix)]
pub(crate) fn read_transport_token() -> Option<String> {
    None
}

/// Reads the transport token published beside endpoint, the port file a client is bound to. The
/// daemon writes daemon.token next to daemon.port, so for the canonical endpoint this is exactly
/// [read_transport_token]; a client bound to another endpoint (an isolated runtime or a test
/// fixture) presents the token of that endpoint instead of the per-user runtime's one.
#[cfg(not(unix))]
pub(crate) fn read_transport_token_for(endpoint: &Path) -> Option<String> {
    read_transport_token_at(&endpoint.with_file_name("daemon.token"))
}

#[cfg(unix)]
pub(crate) fn read_transport_token_for(_endpoint: &Path) -> Option<String> {
    None
}

/// The code the daemon answers with when the credential it was presented cannot belong to the
/// port it answered on.
const TRANSPORT_UNAUTHORIZED_CODE: &str = "TRANSPORT_UNAUTHORIZED";

/// The detail type marking the one failure a straddled pair is retried from.
const TRANSPORT_PAIR_STALE_DETAIL: &str = "transportPairStale";

/// The error a token and a port published by different boots are reported as, and the shape
/// `transport_pair_is_stale` recognises.
fn transport_pair_stale_error(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::InternalError, message)
        .with_details(json!({ "type": TRANSPORT_PAIR_STALE_DETAIL }))
}

/// Whether an attempt failed because the token and the port it read were published by different
/// boots.
///
/// A credential the daemon rejects and a credential that was not on disk when the port was read
/// are the same condition, so both are recognised here and neither is reused.
fn transport_pair_is_stale(error: &IpcError) -> bool {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some(TRANSPORT_PAIR_STALE_DETAIL)
}

/// The error one daemon response is reported as.
///
/// The daemon answers a credential it rejects with `TRANSPORT_UNAUTHORIZED`; that is the straddled
/// pair `connect_and_handshake` re-reads, so it is marked here and every other response keeps the
/// error shape it had.
fn handshake_error_for_response(message: String, code: Option<&str>) -> IpcError {
    if code == Some(TRANSPORT_UNAUTHORIZED_CODE) {
        transport_pair_stale_error(message)
    } else if code == Some("DAEMON_RETIRED") {
        IpcError::new(IpcErrorCode::HostUnavailable, message)
            .with_details(serde_json::json!({ "type": "daemonRetired" }))
    } else {
        IpcError::new(IpcErrorCode::InternalError, message)
    }
}

#[derive(Debug)]
struct RequestAttemptError {
    error: Box<IpcError>,
    may_have_been_delivered: bool,
    /// The peer closed before any reply byte arrived. Delivery is still ambiguous:
    /// the request may have executed before the connection or acknowledgment was lost.
    peer_closed_before_reply: bool,
}

impl RequestAttemptError {
    fn not_delivered(error: IpcError) -> Self {
        Self {
            error: Box::new(error),
            may_have_been_delivered: false,
            peer_closed_before_reply: false,
        }
    }

    fn ambiguous(error: IpcError) -> Self {
        Self {
            error: Box::new(error),
            may_have_been_delivered: true,
            peer_closed_before_reply: false,
        }
    }

    fn peer_closed(error: IpcError) -> Self {
        Self {
            peer_closed_before_reply: true,
            ..Self::ambiguous(error)
        }
    }

    /// The error a failed write or flush is reported as.
    fn from_send_error(error: std::io::Error, what: &str) -> Self {
        let closed = matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::NotConnected
        );
        let error = IpcError::new(
            IpcErrorCode::IoError,
            format!("Request {what} failed: {error}"),
        );
        if closed {
            Self::peer_closed(error)
        } else {
            Self::ambiguous(error)
        }
    }

    fn into_ipc_error(self, req: &DaemonRequest, report_ambiguous: bool) -> IpcError {
        if report_ambiguous && self.may_have_been_delivered {
            ambiguous_delivery_error(req, &self.error)
        } else {
            *self.error
        }
    }
}

pub(crate) fn manual_ssh_response(
    resp: DaemonResponse,
) -> Result<Option<crate::terminal::manual_ssh::ManualSshProcess>, IpcError> {
    use crate::terminal::manual_ssh::{CODE_AMBIGUOUS, CODE_CHANGED, CODE_IO, CODE_UNSUPPORTED};
    match resp {
        DaemonResponse::ManualSshOk { ssh } => Ok(ssh),
        DaemonResponse::Error { message, code, .. } => Err(match code.as_deref() {
            Some(CODE_AMBIGUOUS | CODE_CHANGED | CODE_UNSUPPORTED) => {
                IpcError::new(IpcErrorCode::Unsupported, message)
                    .with_details(serde_json::json!({ "code": code }))
            }
            Some("SESSION_NOT_FOUND") => IpcError::new(IpcErrorCode::SessionNotFound, message),
            Some(CODE_IO) => IpcError::new(IpcErrorCode::IoError, message)
                .with_details(serde_json::json!({ "code": code })),
            Some(_) => IpcError::new(IpcErrorCode::InternalError, message),
            None => IpcError::new(
                IpcErrorCode::DaemonProtocolMismatch,
                format!("Daemon cannot inspect manual SSH sessions: {message}"),
            ),
        }),
        _ => Err(IpcError::internal("Unexpected daemon response")),
    }
}

/// Maps a daemon reply to a write outcome, keeping the daemon's code and details.
fn write_response(resp: DaemonResponse) -> Result<(), IpcError> {
    match resp {
        DaemonResponse::WriteOk => Ok(()),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = local_control_error(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::new(
            IpcErrorCode::InternalError,
            "Unexpected daemon response",
        )),
    }
}

/// Maps a daemon's outcome acknowledgement reply by its structured code, keeping
/// the code in the details so the desktop can tell the failures apart.
pub(crate) fn acknowledge_outcome_response(resp: DaemonResponse) -> Result<(), IpcError> {
    match resp {
        DaemonResponse::AcknowledgeAgentOutcomeOk => Ok(()),
        DaemonResponse::Error { message, code, .. } => {
            let kind = match code.as_deref() {
                Some("SESSION_NOT_FOUND") => IpcErrorCode::SessionNotFound,
                Some("OUTCOME_ACK_NO_MIRROR" | "OUTCOME_ACK_UNSUPPORTED") => {
                    IpcErrorCode::Unsupported
                }
                Some("OUTCOME_ACK_UNCERTAIN") => IpcErrorCode::Timeout,
                Some("OUTCOME_ACK_UNREACHABLE") => IpcErrorCode::HostUnavailable,
                _ => IpcErrorCode::InternalError,
            };
            let error = IpcError::new(kind, message);
            Err(match code {
                Some(code) => error.with_details(json!({ "code": code })),
                None => error,
            })
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon acknowledge agent outcome response",
        )),
    }
}

/// A daemon that serves the prompt requests types every failure, so an untyped error is a daemon
/// that predates them.
fn agent_prompt_failure(response: DaemonResponse) -> IpcError {
    match response {
        DaemonResponse::Error { message, code: Some(code), details } => {
            let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            if details.is_some() {
                error.details = details;
            }
            error
        }
        DaemonResponse::Error { .. } => IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "The running Ferryx daemon predates agent prompt answers; they work after the daemon restarts",
        ),
        _ => IpcError::internal("Unexpected daemon agent prompt response"),
    }
}

fn tunnel_response_error(response: DaemonResponse) -> IpcError {
    match response {
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = IpcError::new(
                code.as_deref()
                    .map(IpcErrorCode::from_code_str)
                    .unwrap_or(IpcErrorCode::InternalError),
                message,
            );
            error.details = details;
            error
        }
        DaemonResponse::WorktreeError { error } => error,
        _ => IpcError::internal("Unexpected daemon tunnel response"),
    }
}

fn request_is_retry_safe(req: &DaemonRequest) -> bool {
    matches!(
        req,
        DaemonRequest::Handshake { .. }
            | DaemonRequest::Ping
            | DaemonRequest::MachineSessionDetail { .. }
            | DaemonRequest::Spawn { .. }
            // Idempotent: an unchanged registration is a no-op and a root mismatch is the same
            // deterministic error, so a stale pooled connection may be retried.
            | DaemonRequest::RegisterWorkspace { .. }
            | DaemonRequest::Hibernate { .. }
            | DaemonRequest::Suspend { .. }
            | DaemonRequest::Resume { .. }
            | DaemonRequest::ListSessions
            | DaemonRequest::ListSessionSummaries
            | DaemonRequest::DescribeLiveSessions
            | DaemonRequest::DirectPathStatus
            | DaemonRequest::SpawnOperationStatus { .. }
            | DaemonRequest::ResourceUsage
            | DaemonRequest::ResourceProcesses { .. }
            | DaemonRequest::PermissionsStatus
            | DaemonRequest::TurnSources { .. }
            | DaemonRequest::AgentPromptGet { .. }
            | DaemonRequest::DescribeSession { .. }
            | DaemonRequest::DiscoverAgentSession { .. }
            | DaemonRequest::ResetAgentState { .. }
            | DaemonRequest::AcknowledgeAgentOutcome { .. }
            | DaemonRequest::LoadSession
            | DaemonRequest::RemoteSetActiveSelection { .. }
            | DaemonRequest::RemoteSetWindowFocused { .. }
            | DaemonRequest::SetSessionVisibility { .. }
            | DaemonRequest::SessionMute { .. }
            | DaemonRequest::PairedTerminalDescriptor { .. }
            | DaemonRequest::RetryPairedSession { .. }
            | DaemonRequest::PairedRecoveryOutcome { .. }
            | DaemonRequest::PairedLoadHistory { .. }
            | DaemonRequest::UpgradeBinary { .. }
            | DaemonRequest::RemoteSessionDetails { .. }
            | DaemonRequest::RetryRemoteSession { .. }
            | DaemonRequest::SupervisorSnapshot { .. }
            | DaemonRequest::SupervisorReadV1 { .. }
            | DaemonRequest::SupervisorSetup {
                request: crate::daemon::protocol::SupervisorSetupAction::Status
                    | crate::daemon::protocol::SupervisorSetupAction::ProjectMemory,
                ..
            }
            | DaemonRequest::AgentMemoryBlock { .. }
            | DaemonRequest::AgentControlSettingsGet
            | DaemonRequest::SupervisorSettings { enabled: None, .. }
            | DaemonRequest::SupervisorBots {
                request: crate::daemon::protocol::SupervisorBotsAction::List
            }
            // A read either answered the stored revision or parked; either answer is repeatable.
            | DaemonRequest::LayoutGet { .. }
            | DaemonRequest::ListCatalogProjects
            | DaemonRequest::ReferenceChatIdentity
            // Readiness never mutates and answers the same either side of a handover gap.
            | DaemonRequest::VaultStatusV1
    ) || team_machine_kind(req).is_some_and(TeamMachineRequestKind::is_retry_safe)
}

/// The frozen team-machine contract of `req`, or `None` for every other request.
fn team_machine_kind(req: &DaemonRequest) -> Option<TeamMachineRequestKind> {
    Some(match req {
        DaemonRequest::AgentGuardRulesGet { .. } => TeamMachineRequestKind::AgentGuardRulesGet,
        DaemonRequest::AgentGuardRulesSet { .. } => TeamMachineRequestKind::AgentGuardRulesSet,
        DaemonRequest::CommitOwnerResolve { .. } => TeamMachineRequestKind::CommitOwnerResolve,
        DaemonRequest::HistorySearchCrossProvider { .. } => {
            TeamMachineRequestKind::HistorySearchCrossProvider
        }
        DaemonRequest::WorkloadWindowAcquire { .. } => {
            TeamMachineRequestKind::WorkloadWindowAcquire
        }
        DaemonRequest::WorkloadWindowRelease { .. } => {
            TeamMachineRequestKind::WorkloadWindowRelease
        }
        DaemonRequest::AccountProfilesList { .. } => TeamMachineRequestKind::AccountProfilesList,
        DaemonRequest::AccountProfilesUpsert { .. } => {
            TeamMachineRequestKind::AccountProfilesUpsert
        }
        DaemonRequest::AccountProfilesDelete { .. } => {
            TeamMachineRequestKind::AccountProfilesDelete
        }
        DaemonRequest::AccountProfilesSetChain { .. } => {
            TeamMachineRequestKind::AccountProfilesSetChain
        }
        DaemonRequest::TerminalInputAckSnapshot { .. } => {
            TeamMachineRequestKind::TerminalInputAckSnapshot
        }
        _ => return None,
    })
}

/// The error for a code-less daemon `Error` answer to a request that shipped with
/// `closeWorkspaceSessionsV1` (`CloseWorkspaceSessions`, `ListCatalogProjects`). A daemon from
/// before them answers a code-less "Malformed request", so only a daemon that does not
/// advertise the capability is `DaemonUpgradeRequired`; a code-less failure from one that does
/// stays an internal error.
fn close_workspace_sessions_capability_error(message: String, advertised: bool) -> IpcError {
    let code = if advertised {
        IpcErrorCode::InternalError
    } else {
        IpcErrorCode::DaemonUpgradeRequired
    };
    IpcError::new(code, message)
}

/// The answer to `CloseWorkspaceSessions`; `advertised` is whether the daemon advertises
/// `closeWorkspaceSessionsV1`. A failure of the request itself carries
/// `CLOSE_WORKSPACE_SESSIONS_FAILED`.
fn close_workspace_sessions_reply(
    response: DaemonResponse,
    advertised: bool,
) -> Result<(), IpcError> {
    match response {
        DaemonResponse::CloseWorkspaceSessionsOk => Ok(()),
        DaemonResponse::Error {
            code: None,
            message,
            ..
        } => Err(close_workspace_sessions_capability_error(
            message, advertised,
        )),
        DaemonResponse::Error { message, .. } => {
            Err(IpcError::new(IpcErrorCode::InternalError, message))
        }
        _ => Err(IpcError::internal("Unexpected daemon response")),
    }
}

fn request_type_name(req: &DaemonRequest) -> &'static str {
    match req {
        DaemonRequest::SshPassword { .. } => "sshPassword",
        DaemonRequest::SshTunnelStart { .. } => "sshTunnelStart",
        DaemonRequest::SshTunnelStop { .. } => "sshTunnelStop",
        DaemonRequest::SshTunnelList => "sshTunnelList",
        DaemonRequest::SshTunnelInvalidateHost { .. } => "sshTunnelInvalidateHost",
        DaemonRequest::SshTunnelSpecsSave { .. } => "sshTunnelSpecsSave",
        DaemonRequest::SshTunnelSpecsReset => "sshTunnelSpecsReset",
        DaemonRequest::SshTunnelForgetHost { .. } => "sshTunnelForgetHost",
        DaemonRequest::Handshake { .. } => "handshake",
        DaemonRequest::Ping => "ping",
        DaemonRequest::MachineSessionDetail { .. } => "machineSessionDetail",
        DaemonRequest::MachineSessionMetadata { .. } => "machineSessionMetadata",
        DaemonRequest::RemoteAllocateAttachSession => "remoteAllocateAttachSession",
        DaemonRequest::MachineGateway => "machineGateway",
        DaemonRequest::MachineMetadataSubscribe { .. } => "machineMetadataSubscribe",
        DaemonRequest::RetryRemoteSession { .. } => "retryRemoteSession",
        DaemonRequest::RemoteSessionDetails { .. } => "remoteSessionDetails",
        DaemonRequest::DetectManualSsh { .. } => "detectManualSsh",
        DaemonRequest::RemoteWrite { .. } => "remoteWrite",
        DaemonRequest::RemoteResize { .. } => "remoteResize",
        DaemonRequest::CreateWorktree { .. } => "createWorktree",
        DaemonRequest::DeleteWorktree { .. } => "deleteWorktree",
        DaemonRequest::RegisterWorkspace { .. } => "registerWorkspace",
        DaemonRequest::LayoutGet { .. } => "layoutGet",
        DaemonRequest::LayoutPut { .. } => "layoutPut",
        DaemonRequest::SyncDesktopLocalProjects { .. } => "syncDesktopLocalProjects",
        DaemonRequest::ListCatalogProjects => "listCatalogProjects",
        DaemonRequest::SyncDesktopSidebar { .. } => "syncDesktopSidebar",
        DaemonRequest::UnregisterWorkspace { .. } => "unregisterWorkspace",
        DaemonRequest::CloseWorkspaceSessions { .. } => "closeWorkspaceSessions",
        DaemonRequest::Spawn { .. } => "spawn",
        DaemonRequest::SpawnOperationStatus { .. } => "spawnOperationStatus",
        DaemonRequest::CancelSpawnOperation { .. } => "cancelSpawnOperation",
        DaemonRequest::Write { .. } => "write",
        DaemonRequest::PasteWrite { .. } => "pasteWrite",
        DaemonRequest::BeginPaste { .. } => "beginPaste",
        DaemonRequest::CancelPaste { .. } => "cancelPaste",
        DaemonRequest::Resize { .. } => "resize",
        DaemonRequest::Signal { .. } => "signal",
        DaemonRequest::Close { .. } => "close",
        DaemonRequest::Hibernate { .. } => "hibernate",
        DaemonRequest::Suspend { .. } => "suspend",
        DaemonRequest::Resume { .. } => "resume",
        DaemonRequest::ListSessions => "listSessions",
        DaemonRequest::ListSessionSummaries => "listSessionSummaries",
        DaemonRequest::DescribeLiveSessions => "describeLiveSessions",
        DaemonRequest::DirectPathStatus => "directPathStatus",
        DaemonRequest::DescribeSession { .. } => "describeSession",
        DaemonRequest::DiscoverAgentSession { .. } => "discoverAgentSession",
        DaemonRequest::ResetAgentState { .. } => "resetAgentState",
        DaemonRequest::AcknowledgeAgentOutcome { .. } => "acknowledgeAgentOutcome",
        DaemonRequest::Attach { .. } => "attach",
        DaemonRequest::SaveSession { .. } => "saveSession",
        DaemonRequest::LoadSession => "loadSession",
        DaemonRequest::ClearSession => "clearSession",
        DaemonRequest::RemoteGetStatus => "remoteGetStatus",
        DaemonRequest::GetCapabilities => "getCapabilities",
        DaemonRequest::VaultStatusV1 => "vaultStatusV1",
        DaemonRequest::VaultOwnerV1 { .. } => "vaultOwnerV1",
        DaemonRequest::ResourceUsage => "resourceUsage",
        DaemonRequest::ResourceProcesses { .. } => "resourceProcesses",
        DaemonRequest::KillProcess { .. } => "killProcess",
        DaemonRequest::PermissionsStatus => "permissionsStatus",
        DaemonRequest::RequestPermission { .. } => "requestPermission",
        DaemonRequest::TurnSources { .. } => "turnSources",
        DaemonRequest::AgentPromptGet { .. } => "agentPromptGet",
        DaemonRequest::AgentPromptAnswer { .. } => "agentPromptAnswer",
        DaemonRequest::AgentPromptResolveAmbiguous { .. } => "agentPromptResolveAmbiguous",
        DaemonRequest::PairedHostList => "pairedHostList",
        DaemonRequest::PairedHostReachabilityList => "pairedHostReachabilityList",
        DaemonRequest::PairedHostPlatformList => "pairedHostPlatformList",
        DaemonRequest::PairedHostRouteList => "pairedHostRouteList",
        DaemonRequest::PairedTerminalReattach { .. } => "pairedTerminalReattach",
        DaemonRequest::PairedTerminalDetach { .. } => "pairedTerminalDetach",
        DaemonRequest::RetryPairedSession { .. } => "retryPairedSession",
        DaemonRequest::PairedRecoveryOutcome { .. } => "pairedRecoveryOutcome",
        DaemonRequest::PairedLoadHistory { .. } => "pairedLoadHistory",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedOwnerAudit { .. } => "qaPairedOwnerAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedOwnerWaitState { .. } => "qaPairedOwnerWaitState",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedOwnerRetry { .. } => "qaPairedOwnerRetry",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedDropLoopbackTransport { .. } => "qaPairedDropLoopbackTransport",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedCancelPendingDial { .. } => "qaPairedCancelPendingDial",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedRouteReceipt { .. } => "qaPairedRouteReceipt",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedColdDescriptor { .. } => "qaPairedColdDescriptor",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedDialAudit { .. } => "qaPairedDialAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedMutation { .. } => "qaPairedMutation",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedHostDeliveryArmFence { .. } => "qaPairedHostDeliveryArmFence",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedHostDeliverySealFence { .. } => "qaPairedHostDeliverySealFence",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaPairedHostDeliveryAudit { .. } => "qaPairedHostDeliveryAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaCreateRemoteSession { .. } => "qaCreateRemoteSession",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerMutation { .. } => "qaRemoteOwnerMutation",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerAudit { .. } => "qaRemoteOwnerAudit",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerWaitState { .. } => "qaRemoteOwnerWaitState",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerWaitRefusals { .. } => "qaRemoteOwnerWaitRefusals",
        #[cfg(feature = "local-split-qa")]
        DaemonRequest::QaRemoteOwnerReleaseFaultRoute { .. } => "qaRemoteOwnerReleaseFaultRoute",
        DaemonRequest::PairedTerminalDescriptor { .. } => "pairedTerminalDescriptor",
        DaemonRequest::PairedHostOperation { .. } => "pairedHostOperation",
        DaemonRequest::PairedExecAttach { .. } => "pairedExecAttach",
        DaemonRequest::PairedBrowserAttach { .. } => "pairedBrowserAttach",
        DaemonRequest::PairedTcpForwardAttach { .. } => "pairedTcpForwardAttach",
        DaemonRequest::PairedSshAttach { .. } => "pairedSshAttach",
        DaemonRequest::PairedHostRead { .. } => "pairedHostRead",
        DaemonRequest::PairedHostSshRoute { .. } => "pairedHostSshRoute",
        DaemonRequest::SshInstallProgress { .. } => "sshInstallProgress",
        DaemonRequest::PairedHostPair { .. } => "pairedHostPair",
        DaemonRequest::PairedHostMigrateLegacy { .. } => "pairedHostMigrateLegacy",
        DaemonRequest::PairedHostRedeemGrant { .. } => "pairedHostRedeemGrant",
        DaemonRequest::PairedHostClientAttachKey => "pairedHostClientAttachKey",
        DaemonRequest::PairedHostReconcile => "pairedHostReconcile",
        DaemonRequest::PairedHostAdoptAccountSession { .. } => "pairedHostAdoptAccountSession",
        DaemonRequest::PairedHostForget { .. } => "pairedHostForget",
        DaemonRequest::PairedHostRevoke { .. } => "pairedHostRevoke",
        DaemonRequest::RemoteCreateMachinePairingCode => "remoteCreateMachinePairingCode",
        DaemonRequest::RemoteIssueSshGrant { .. } => "remoteIssueSshGrant",
        DaemonRequest::RemoteConfigure { .. } => "remoteConfigure",
        DaemonRequest::RemoteCreatePairingCode { .. } => "remoteCreatePairingCode",
        DaemonRequest::RemoteListDevices => "remoteListDevices",
        DaemonRequest::RemoteRevokeDevice { .. } => "remoteRevokeDevice",
        DaemonRequest::RemoteSetDevicePermission { .. } => "remoteSetDevicePermission",
        DaemonRequest::RemoteSetActiveSelection { .. } => "remoteSetActiveSelection",
        DaemonRequest::RemoteGetActiveSelection => "remoteGetActiveSelection",
        DaemonRequest::RemoteSetWindowFocused { .. } => "remoteSetWindowFocused",
        DaemonRequest::SetSessionVisibility { .. } => "setSessionVisibility",
        DaemonRequest::SessionMute { .. } => "sessionMute",
        DaemonRequest::SubscribeRemoteEvents => "subscribeRemoteEvents",
        DaemonRequest::UpgradeBinary { .. } => "upgradeBinary",
        DaemonRequest::PrepareHandover => "prepareHandover",
        DaemonRequest::TransferSessions { .. } => "transferSessions",
        DaemonRequest::CommitHandover { .. } => "commitHandover",
        DaemonRequest::AbortHandover => "abortHandover",
        DaemonRequest::ReleaseRetainedSession { .. } => "releaseRetainedSession",
        DaemonRequest::UploadClipboardImage { .. } => "uploadClipboardImage",
        DaemonRequest::SubscribeDag { .. } => "subscribeDag",
        DaemonRequest::UnsubscribeDag { .. } => "unsubscribeDag",
        DaemonRequest::Shutdown => "shutdown",
        DaemonRequest::AgentControl { .. } => "agentControl",
        DaemonRequest::AgentControlSettingsGet => "agentControlSettingsGet",
        DaemonRequest::AgentControlSettingsSet { .. } => "agentControlSettingsSet",
        DaemonRequest::AgentControlEnableOwner => "agentControlEnableOwner",
        DaemonRequest::SupervisorGlobalPause { .. } => "supervisorGlobalPause",
        DaemonRequest::SupervisorSettings { .. } => "supervisorSettings",
        DaemonRequest::SupervisorActionUndo { .. } => "supervisorActionUndo",
        DaemonRequest::SupervisorHubStart { .. } => "supervisorHubStart",
        DaemonRequest::SupervisorBots { .. } => "supervisorBots",
        DaemonRequest::GetAgentIntegration => "getAgentIntegration",
        DaemonRequest::SetAgentIntegration { .. } => "setAgentIntegration",
        DaemonRequest::SupervisorDispatch { .. } => "supervisorDispatch",
        DaemonRequest::SupervisorSnapshot { .. } => "supervisorSnapshot",
        DaemonRequest::SupervisorSetPaused { .. } => "supervisorSetPaused",
        DaemonRequest::SupervisorHandOver { .. } => "supervisorHandOver",
        DaemonRequest::SupervisorGoal { .. } => "supervisorGoal",
        DaemonRequest::SupervisorEngine { .. } => "supervisorEngine",
        DaemonRequest::SupervisorMoveHere { .. } => "supervisorMoveHere",
        DaemonRequest::SupervisorChatToken { .. } => "supervisorChatToken",
        DaemonRequest::SupervisorRequestV1 { .. } => "supervisorRequestV1",
        DaemonRequest::SupervisorReadV1 { .. } => "supervisorReadV1",
        DaemonRequest::Mail { .. } => "mail",
        DaemonRequest::MailStatus => "mailStatus",
        DaemonRequest::SubscribeMail => "subscribeMail",
        DaemonRequest::SubscribeGrid { .. } => "subscribeGrid",
        DaemonRequest::SubscribeMailPassive => "subscribeMailPassive",
        DaemonRequest::MailImportLegacy { .. } => "mailImportLegacy",
        DaemonRequest::LaneLifecycle { .. } => "laneLifecycle",
        DaemonRequest::SupervisorConverseV1 { .. } => "supervisorConverseV1",
        DaemonRequest::SupervisorChatV1 { .. } => "supervisorChatV1",
        DaemonRequest::SupervisorSetup { .. } => "supervisorSetup",
        DaemonRequest::RemoteDesktopHostGet => "remoteDesktopHostGet",
        DaemonRequest::RemoteDesktopHostSet { .. } => "remoteDesktopHostSet",
        DaemonRequest::RemoteDesktopHostMicRefresh => "remoteDesktopHostMicRefresh",
        DaemonRequest::RemoteDesktopHostRespond { .. } => "remoteDesktopHostRespond",
        DaemonRequest::RemoteDesktopLocalPair { .. } => "remoteDesktopLocalPair",
        DaemonRequest::ReferenceChatIdentity => "referenceChatIdentity",
        DaemonRequest::AgentMemoryBlock { .. } => "agentMemoryBlock",
        DaemonRequest::ReferenceChat { .. } => "referenceChat",
        DaemonRequest::ReferenceChatFile { .. } => "referenceChatFile",
        DaemonRequest::Browser { .. } => "browser",
        DaemonRequest::HostCapabilities { .. } => "hostCapabilities",
        DaemonRequest::AgentGuardRulesGet { .. } => "agentGuardRulesGet",
        DaemonRequest::AgentGuardRulesSet { .. } => "agentGuardRulesSet",
        DaemonRequest::CommitOwnerResolve { .. } => "commitOwnerResolve",
        DaemonRequest::HistorySearchCrossProvider { .. } => "historySearchCrossProvider",
        DaemonRequest::WorkloadWindowAcquire { .. } => "workloadWindowAcquire",
        DaemonRequest::WorkloadWindowRelease { .. } => "workloadWindowRelease",
        DaemonRequest::AccountProfilesList { .. } => "accountProfilesList",
        DaemonRequest::AccountProfilesUpsert { .. } => "accountProfilesUpsert",
        DaemonRequest::AccountProfilesDelete { .. } => "accountProfilesDelete",
        DaemonRequest::AccountProfilesSetChain { .. } => "accountProfilesSetChain",
        DaemonRequest::TerminalInputAckSnapshot { .. } => "terminalInputAckSnapshot",
    }
}

/// The team-machine daemon requests whose `DaemonRequest` arms land together with their
/// handlers. Their wire type, gating capability and retry class are frozen here, so when those
/// arms join `request_is_retry_safe` and `request_type_name` they follow a fixed contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamMachineRequestKind {
    AgentGuardRulesGet,
    AgentGuardRulesSet,
    CommitOwnerResolve,
    HistorySearchCrossProvider,
    WorkloadWindowAcquire,
    WorkloadWindowRelease,
    AccountProfilesList,
    AccountProfilesUpsert,
    AccountProfilesDelete,
    AccountProfilesSetChain,
    TerminalInputAckSnapshot,
}

impl TeamMachineRequestKind {
    pub const ALL: [Self; 11] = [
        Self::AgentGuardRulesGet,
        Self::AgentGuardRulesSet,
        Self::CommitOwnerResolve,
        Self::HistorySearchCrossProvider,
        Self::WorkloadWindowAcquire,
        Self::WorkloadWindowRelease,
        Self::AccountProfilesList,
        Self::AccountProfilesUpsert,
        Self::AccountProfilesDelete,
        Self::AccountProfilesSetChain,
        Self::TerminalInputAckSnapshot,
    ];

    /// The `type` tag the request carries on the daemon wire.
    pub fn wire_type(self) -> &'static str {
        match self {
            Self::AgentGuardRulesGet => "agentGuardRulesGet",
            Self::AgentGuardRulesSet => "agentGuardRulesSet",
            Self::CommitOwnerResolve => "commitOwnerResolve",
            Self::HistorySearchCrossProvider => "historySearchCrossProvider",
            Self::WorkloadWindowAcquire => "workloadWindowAcquire",
            Self::WorkloadWindowRelease => "workloadWindowRelease",
            Self::AccountProfilesList => "accountProfilesList",
            Self::AccountProfilesUpsert => "accountProfilesUpsert",
            Self::AccountProfilesDelete => "accountProfilesDelete",
            Self::AccountProfilesSetChain => "accountProfilesSetChain",
            Self::TerminalInputAckSnapshot => "terminalInputAckSnapshot",
        }
    }

    /// The capability a daemon advertises before a client may send the request.
    pub fn capability(self) -> &'static str {
        use crate::daemon::protocol as p;
        match self {
            Self::AgentGuardRulesGet | Self::AgentGuardRulesSet => p::AGENT_GUARD_V1,
            Self::CommitOwnerResolve => p::COMMIT_ATTRIBUTION_V1,
            Self::HistorySearchCrossProvider => p::HISTORY_SEARCH_V1,
            Self::WorkloadWindowAcquire | Self::WorkloadWindowRelease => p::RESOURCE_PRESSURE_V1,
            Self::AccountProfilesList
            | Self::AccountProfilesUpsert
            | Self::AccountProfilesDelete
            | Self::AccountProfilesSetChain => p::ACCOUNT_PROFILES_V1,
            Self::TerminalInputAckSnapshot => p::INPUT_ACK_V1,
        }
    }

    /// Reads answer the same either side of a dropped connection, so they may be resent.
    /// Every write may already be applied when the connection drops and is never resent.
    pub fn is_retry_safe(self) -> bool {
        match self {
            Self::AgentGuardRulesGet
            | Self::CommitOwnerResolve
            | Self::HistorySearchCrossProvider
            | Self::AccountProfilesList
            | Self::TerminalInputAckSnapshot => true,
            Self::AgentGuardRulesSet
            | Self::WorkloadWindowAcquire
            | Self::WorkloadWindowRelease
            | Self::AccountProfilesUpsert
            | Self::AccountProfilesDelete
            | Self::AccountProfilesSetChain => false,
        }
    }
}

#[cfg(test)]
mod team_machine_request_kind_tests {
    use super::TeamMachineRequestKind;

    #[test]
    fn writes_are_never_retry_safe_and_every_kind_is_gated() {
        let writes = [
            TeamMachineRequestKind::AgentGuardRulesSet,
            TeamMachineRequestKind::WorkloadWindowAcquire,
            TeamMachineRequestKind::WorkloadWindowRelease,
            TeamMachineRequestKind::AccountProfilesUpsert,
            TeamMachineRequestKind::AccountProfilesDelete,
            TeamMachineRequestKind::AccountProfilesSetChain,
        ];
        for kind in TeamMachineRequestKind::ALL {
            assert_eq!(kind.is_retry_safe(), !writes.contains(&kind), "{kind:?}");
            assert!(
                crate::daemon::protocol::TEAM_MACHINE_CAPABILITIES.contains(&kind.capability()),
                "{kind:?}"
            );
        }
        let mut types: Vec<_> = TeamMachineRequestKind::ALL
            .iter()
            .map(|kind| kind.wire_type())
            .collect();
        types.sort_unstable();
        types.dedup();
        assert_eq!(
            types.len(),
            TeamMachineRequestKind::ALL.len(),
            "wire types are distinct"
        );
    }

    #[test]
    fn every_kind_names_the_wire_tag_its_request_serializes_with() {
        use crate::daemon::protocol::DaemonRequest as R;
        use crate::daemon::protocol::*;
        let requests = [
            R::AgentGuardRulesGet {
                request: AgentGuardRulesGetReq {
                    request_id: "r".into(),
                    session_id: None,
                },
            },
            R::AgentGuardRulesSet {
                request: AgentGuardRulesSetReq {
                    request_id: "r".into(),
                    rules: Vec::new(),
                    expected_revision: None,
                },
            },
            R::CommitOwnerResolve {
                request: CommitOwnerResolveReq {
                    request_id: "r".into(),
                    repo_id: "ws".into(),
                    commit_sha: "abc".into(),
                },
            },
            R::HistorySearchCrossProvider {
                request: HistorySearchCrossProviderReq {
                    request_id: "r".into(),
                    query: "q".into(),
                    providers: Vec::new(),
                    limit: 1,
                    cursor: None,
                },
            },
            R::WorkloadWindowAcquire {
                request: WorkloadWindowAcquireReq {
                    request_id: "r".into(),
                    workload: "heavy".into(),
                    weight: 1,
                    ttl_ms: 1,
                },
            },
            R::WorkloadWindowRelease {
                request: WorkloadWindowReleaseReq {
                    request_id: "r".into(),
                    window_id: "w".into(),
                },
            },
            R::AccountProfilesList {
                request: AccountProfilesListReq {
                    request_id: "r".into(),
                    provider: None,
                },
            },
            R::AccountProfilesUpsert {
                request: AccountProfilesUpsertReq {
                    request_id: "r".into(),
                    profile: AccountProfile {
                        id: "a".into(),
                        provider: "claude".into(),
                        label: "A".into(),
                        email_hint: None,
                    },
                },
            },
            R::AccountProfilesDelete {
                request: AccountProfilesDeleteReq {
                    request_id: "r".into(),
                    profile_id: "a".into(),
                },
            },
            R::AccountProfilesSetChain {
                request: AccountProfilesSetChainReq {
                    request_id: "r".into(),
                    provider: "claude".into(),
                    chain: Vec::new(),
                },
            },
            R::TerminalInputAckSnapshot {
                key: crate::remote::input_ack::InputStreamKey {
                    client_instance_id: "c".into(),
                    backend_session_id: "s".into(),
                    pty_incarnation: "i".into(),
                    input_epoch: 1,
                },
            },
        ];
        assert_eq!(requests.len(), TeamMachineRequestKind::ALL.len());
        for request in &requests {
            let kind = super::team_machine_kind(request).expect("team-machine request");
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(wire["type"], kind.wire_type(), "{kind:?}");
            assert_eq!(super::request_type_name(request), kind.wire_type());
            assert_eq!(
                super::request_is_retry_safe(request),
                kind.is_retry_safe(),
                "{kind:?}"
            );
            let decoded: DaemonRequest = serde_json::from_value(wire).unwrap();
            assert_eq!(super::team_machine_kind(&decoded), Some(kind));
        }
        assert_eq!(super::team_machine_kind(&R::Ping), None);
    }
}

fn ambiguous_delivery_error(req: &DaemonRequest, cause: &IpcError) -> IpcError {
    IpcError::new(
        IpcErrorCode::IoError,
        format!(
            "Daemon request '{}' may have been delivered before the connection failed; refusing automatic retry",
            request_type_name(req)
        ),
    )
    .with_details(json!({
        "type": "ambiguousDelivery",
        "requestType": request_type_name(req),
        "causeCode": cause.code,
        "causeMessage": cause.message,
        // A mail send the reply was lost for keeps running in the daemon; retrying it with the
        // same arguments joins that send (or gets its answer) instead of sending a second copy
        // (`mail_service::send_dedupe_key`).
        "retryJoinsSend": matches!(
            req,
            DaemonRequest::Mail { method, args }
                if crate::daemon::mail_service::send_dedupe_key(method, args).is_some()
        ),
    }))
}

/// Whether a failed daemon request may still have been applied: the daemon itself answered
/// `OPERATION_OUTCOME_UNKNOWN`, or the connection failed after the request was written
/// ([`ambiguous_delivery_error`]). A caller that forwards a mutation reports such a failure as an
/// unknown outcome and never resends it.
pub(crate) fn delivery_outcome_unknown(error: &IpcError) -> bool {
    let delivery = error
        .details
        .as_ref()
        .and_then(|details| details.get("type"))
        .and_then(serde_json::Value::as_str);
    error.code == IpcErrorCode::OperationOutcomeUnknown || delivery == Some("ambiguousDelivery")
}

/// The `details.cause` of a pane-chat refusal from this computer's own daemon when it predates
/// the pane-chat forwards (`paneChatForwardV1`).
pub(crate) const LOCAL_DAEMON_TOO_OLD_CAUSE: &str = "localDaemonTooOld";

/// This computer's daemon predates the pane-chat forwards. Named by `details.cause`, so the chat
/// pane words it once and offers no Retry: the same daemon answers the same way until it updates.
pub(crate) fn local_daemon_too_old_for_chat() -> IpcError {
    IpcError::new(
        IpcErrorCode::DaemonUpgradeRequired,
        "The running Ferryx daemon predates chat on paired panes; it works after the daemon restarts",
    )
    .with_details(json!({ "cause": LOCAL_DAEMON_TOO_OLD_CAUSE }))
}

fn daemon_socket_trust_error(message: String) -> IpcError {
    IpcError::new(
        IpcErrorCode::IoError,
        format!("Refusing untrusted daemon socket: {message}"),
    )
    .with_details(json!({
        "type": "daemonSocketTrustValidation",
    }))
}

fn daemon_protocol_mismatch_error(expected_version: u32, received_version: u32) -> IpcError {
    IpcError::new(
        IpcErrorCode::DaemonProtocolMismatch,
        "Ferryx daemon protocol version mismatch",
    )
    .with_details(json!({
        "expectedVersion": expected_version,
        "receivedVersion": received_version,
    }))
}

fn split_transport_error(
    mut error: IpcError,
    identity: Option<&SplitIdentity>,
    stage: &str,
    delivery: SplitDelivery,
) -> IpcError {
    let mut details = error.details.take().unwrap_or_else(|| json!({}));
    if !details.is_object() {
        details = json!({"causeDetails": details});
    }
    details["stage"] = json!(stage);
    details["delivery"] = json!(delivery);
    // A transport failure never proves an operation absent or a child dead.
    if details.get("operationState").is_none() {
        details["operationState"] = json!("unknown");
    }
    if let Some(identity) = identity {
        details["requestId"] = json!(identity.request_id);
        details["originEpoch"] = json!(identity.origin_epoch);
    }
    error.with_details(details)
}

async fn split_until<T>(
    deadline: tokio::time::Instant,
    identity: Option<&SplitIdentity>,
    stage: &str,
    delivery: SplitDelivery,
    future: impl std::future::Future<Output = Result<T, IpcError>>,
) -> Result<T, IpcError> {
    // timeout_at polls a ready future before its timer. Explicitly prevent an
    // already-expired attempt from writing even on a writable socket.
    if tokio::time::Instant::now() >= deadline {
        return Err(split_transport_error(
            IpcError::new(
                IpcErrorCode::SpawnAttemptTimeout,
                "Split attempt deadline elapsed",
            ),
            identity,
            stage,
            delivery,
        ));
    }
    match tokio::time::timeout_at(deadline, future).await {
        Ok(result) => {
            result.map_err(|error| split_transport_error(error, identity, stage, delivery))
        }
        Err(_) => Err(split_transport_error(
            IpcError::new(
                IpcErrorCode::SpawnAttemptTimeout,
                "Split attempt deadline elapsed",
            ),
            identity,
            stage,
            delivery,
        )),
    }
}

/// Every await uses the original deadline. The caller owns and drops the whole
/// connection on error/cancellation; a partial line must never return to a pool.
async fn split_exchange_until<R, W>(
    reader: &mut R,
    writer: &mut W,
    request: &DaemonRequest,
    identity: Option<&SplitIdentity>,
    deadline: tokio::time::Instant,
    handshake: bool,
) -> Result<DaemonResponse, IpcError>
where
    R: AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut bytes = serde_json::to_vec(request).map_err(|error| {
        split_transport_error(
            IpcError::new(IpcErrorCode::ParseError, error.to_string()),
            identity,
            "serialize",
            SplitDelivery::NotSent,
        )
    })?;
    bytes.push(b'\n');
    // Before polling write_all there can be no delivery. Once polled, an
    // unknown prefix may reach the peer, including the complete request.
    split_until(
        deadline,
        identity,
        "beforeWrite",
        SplitDelivery::NotSent,
        async { Ok(()) },
    )
    .await?;
    let delivery = if handshake {
        SplitDelivery::NotSent
    } else {
        SplitDelivery::Ambiguous
    };
    split_until(
        deadline,
        identity,
        if handshake { "handshakeWrite" } else { "write" },
        delivery,
        async {
            writer
                .write_all(&bytes)
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        },
    )
    .await?;
    split_until(
        deadline,
        identity,
        if handshake { "handshakeFlush" } else { "flush" },
        delivery,
        async {
            writer
                .flush()
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
        },
    )
    .await?;
    let mut line = String::new();
    split_until(
        deadline,
        identity,
        if handshake { "handshakeRead" } else { "read" },
        delivery,
        async {
            let count = reader
                .read_line(&mut line)
                .await
                .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))?;
            if count == 0 || !line.ends_with('\n') {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "Daemon disconnected before a complete response",
                ));
            }
            serde_json::from_str(&line)
                .map_err(|error| IpcError::new(IpcErrorCode::ParseError, error.to_string()))
        },
    )
    .await
}

/// The two directions of [`DaemonClient::attach_paired_browser`]. An incoming message is a kind
/// byte (`0x01` binary, `0x02` text) followed by its payload.
pub struct PairedBrowserMessages {
    pub outgoing: mpsc::Sender<String>,
    pub incoming: mpsc::Receiver<Vec<u8>>,
}

struct ActiveConnection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    capabilities: Vec<String>,
}

/// Default budget for one daemon request/response exchange.
const DEFAULT_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Budget for one mail method; see `request_timeout`.
const MAIL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Budget for a mutating supervisor goal action. An approve waits in `send_confirmed` for the
/// pane to start the turn (up to the 120s turn-start maximum), so the client must outlast it
/// and let the daemon report the outcome. Matches the CLI's `GOAL_CLI_TIMEOUT`.
const SUPERVISOR_GOAL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// A chat send: the 600 s turn ceiling plus the forward and storage margin.
const SUPERVISOR_CHAT_TURN_REQUEST_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(660);
/// Setup run: the import turn plus, on the first macOS/Linux run, the agent runtime download.
const SUPERVISOR_SETUP_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20 * 60);
const REMOTE_DESKTOP_SET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
/// An owner vault operation blocks on OS presence (the broker's approval and presence budgets
/// are 120 s), so the default 15 s would abandon a confirmation the owner is still answering.
const VAULT_OWNER_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);
/// Outlasts the reference input queue's 45 s submit deadline so the daemon reports the outcome.
const REFERENCE_CHAT_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// `ssh::daemon_route::route`: two probes, a Ferryx install (installer 180 s, then `service
/// install` up to 70 s), and the SSH pairing handshake. Outlasts them so the daemon answers.
const SSH_DAEMON_ROUTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(420);
/// A forwarded chat file runs two paired exchanges, the owner's capability document and then the
/// file itself, each bounded by `VAULT_SYNC_REQUEST_TIMEOUT`. The client outlasts both, so the
/// daemon's answer always arrives first: the owner's own reply, or `OPERATION_OUTCOME_UNKNOWN`
/// when a dispatched upload's exchange ran out of time or lost its pairing generation mid-flight.
const REFERENCE_CHAT_FILE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
    crate::paired_host::client::VAULT_SYNC_REQUEST_TIMEOUT.as_secs() * 2 + 15,
);
/// A layout long-poll parks for 25 s in the daemon; the reply must outlast that park.
const LAYOUT_LONG_POLL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);

/// Whether the daemon answers only after a model turn or an equally long supervisor action: the
/// requests of the chat-turn, supervisor-goal and setup-run timeout classes that change something.
fn answered_after_a_turn(request: &DaemonRequest) -> bool {
    use crate::daemon::protocol::{SupervisorBotsAction, SupervisorSetupAction};
    match request {
        DaemonRequest::SupervisorChatV1 { op, .. } => matches!(
            op,
            ferryx_hub::supervisor_chat::ops::ChatOp::SendTurn { .. }
        ),
        DaemonRequest::SupervisorConverseV1 { .. }
        | DaemonRequest::SupervisorRequestV1 { .. }
        | DaemonRequest::SupervisorMoveHere { .. } => true,
        DaemonRequest::SupervisorGoal { request, .. } => request.mutates(),
        DaemonRequest::SupervisorSetup {
            request: SupervisorSetupAction::Run { .. },
            ..
        } => true,
        DaemonRequest::SupervisorBots {
            request: SupervisorBotsAction::Forward { request, .. },
        } => answered_after_a_turn(request),
        DaemonRequest::SupervisorBots { request } => !matches!(request, SupervisorBotsAction::List),
        _ => false,
    }
}

fn request_timeout(request: &DaemonRequest) -> std::time::Duration {
    match request {
        DaemonRequest::SupervisorGoal { request, .. } if request.mutates() => {
            SUPERVISOR_GOAL_REQUEST_TIMEOUT
        }
        // A cancel stops the worker's pane before it answers.
        DaemonRequest::SupervisorRequestV1 { .. } | DaemonRequest::SupervisorConverseV1 { .. } => {
            SUPERVISOR_GOAL_REQUEST_TIMEOUT
        }
        // A send runs the harness turn on the holder (up to 600 s), possibly after a forward.
        DaemonRequest::SupervisorChatV1 {
            op: ferryx_hub::supervisor_chat::ops::ChatOp::SendTurn { .. },
            ..
        } => SUPERVISOR_CHAT_TURN_REQUEST_TIMEOUT,
        DaemonRequest::SupervisorChatV1 { .. } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // A stop or answer for a paired computer's pane runs the paired mutation: capabilities,
        // journal and the mutation itself. A flat 15 s would call a slow success outcome-unknown.
        DaemonRequest::AgentControl {
            host_id: Some(_),
            request:
                crate::agent_control::AgentControlOp::Stop { .. }
                | crate::agent_control::AgentControlOp::Answer { .. }
                | crate::agent_control::AgentControlOp::Spawn { .. },
            ..
        } => DaemonClient::PAIRED_MUTATION_OUTER_TIMEOUT,
        // A delivery waits for the pane to be ready, the input queue's submit, then the turn
        // start; the flat 15 s would call a delivery still waiting on its pane outcome-unknown.
        // The same budget the paired path uses, so the daemon always answers first.
        DaemonRequest::AgentControl {
            request: crate::agent_control::AgentControlOp::Deliver { .. },
            ..
        } => DaemonClient::outer_deadline_for_request(request),
        // A move waits for the holder's final checkpoint, its transfer and the import.
        DaemonRequest::SupervisorMoveHere { .. } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // A host stops one hub and opens another; a move also transfers a checkpoint.
        // A forwarded request waits as long as the request it wraps.
        DaemonRequest::SupervisorBots {
            request: crate::daemon::protocol::SupervisorBotsAction::Forward { request, .. },
        } => request_timeout(request).max(SUPERVISOR_GOAL_REQUEST_TIMEOUT),
        DaemonRequest::SupervisorBots { .. } => SUPERVISOR_GOAL_REQUEST_TIMEOUT,
        // Setup run can host the owner-memory import turn in the same exchange (a live Ready
        // engine seeds before answering), and an import turn is a full model turn: the todo12
        // probes measured 12-25 s per turn on an idle engine, and a 15 s budget cut the first
        // import off mid-turn. The hub aborts that turn when this client hangs up, which left the
        // durable ingest session in waiting_human/interrupted_run and every later prompt timed
        // out (todo12 root cause). 180 s is the budget the other long supervisor actions use:
        // ~7x the measured import turn, still under the hub's own 600 s engine turn ceiling
        // (crates/ferryx-hub/src/meta/mhc_profile.rs, MhcTimeouts::turn). On macOS and Linux the
        // first run also downloads the agent runtime (mhc + bun, about 120 MB; mhc_install.rs),
        // and hanging up cancels that install, so a slow link would never finish it: the run
        // gets SUPERVISOR_SETUP_RUN_TIMEOUT. A stalled download still fails on its own read
        // timeout long before that.
        DaemonRequest::SupervisorSetup {
            request: crate::daemon::protocol::SupervisorSetupAction::Run { .. },
            ..
        } => SUPERVISOR_SETUP_RUN_TIMEOUT,
        // Turning the remote desktop host on probes capture and binds; the host bounds that at 30 s.
        DaemonRequest::RemoteDesktopHostSet { .. }
        | DaemonRequest::RemoteDesktopLocalPair { .. } => REMOTE_DESKTOP_SET_TIMEOUT,
        DaemonRequest::ReferenceChat { .. } => REFERENCE_CHAT_REQUEST_TIMEOUT,
        DaemonRequest::ReferenceChatFile { .. } => REFERENCE_CHAT_FILE_REQUEST_TIMEOUT,
        // A mail method can be an SMTP send (lettre's own 10 s connect plus the DATA phase), an
        // IMAP round trip with an OAuth refresh, a full-folder sync or an AI call.
        DaemonRequest::Mail { .. } | DaemonRequest::MailImportLegacy { .. } => MAIL_REQUEST_TIMEOUT,
        // Presence confirmation runs inside the broker, so this outlasts it.
        DaemonRequest::VaultOwnerV1 { .. } => VAULT_OWNER_REQUEST_TIMEOUT,
        DaemonRequest::LayoutGet {
            after_revision: Some(_),
            ..
        } => LAYOUT_LONG_POLL_REQUEST_TIMEOUT,
        // A forwarded command runs capabilities, journal and the command on the host, and a
        // `wait` command parks there until its condition or timeout: the 15 s default would
        // report a live command as failed while the host still applies it.
        DaemonRequest::Browser {
            host_id: Some(_), ..
        } => DaemonClient::PAIRED_MUTATION_OUTER_TIMEOUT,
        DaemonRequest::HostCapabilities { .. } => DaemonClient::PAIRED_QUERY_OUTER_TIMEOUT,
        // Routing an SSH host, alone or inside a new SSH pane's spawn, may install Ferryx there
        // first: see `SSH_DAEMON_ROUTE_TIMEOUT`.
        DaemonRequest::PairedHostSshRoute { .. } => SSH_DAEMON_ROUTE_TIMEOUT,
        DaemonRequest::Spawn { workspace_id, .. } if workspace_id.starts_with("ssh:") => {
            SSH_DAEMON_ROUTE_TIMEOUT
        }
        _ => DEFAULT_REQUEST_TIMEOUT,
    }
}

impl ActiveConnection {
    fn has_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }

    fn needs_capability_fallback(&self, required: &str) -> bool {
        !self.has_capability(required) && !self.has_capability(HANDSHAKE_FULL_CAPABILITIES_V1)
    }

    fn merge_capabilities(&mut self, fetched: Vec<String>) {
        for capability in fetched {
            if !self.has_capability(&capability) {
                self.capabilities.push(capability);
            }
        }
        if !self.has_capability(HANDSHAKE_FULL_CAPABILITIES_V1) {
            self.capabilities
                .push(HANDSHAKE_FULL_CAPABILITIES_V1.to_string());
        }
    }

    async fn request(
        &mut self,
        req: &DaemonRequest,
    ) -> Result<DaemonResponse, RequestAttemptError> {
        self.request_with_timeout(req, request_timeout(req)).await
    }

    async fn request_with_timeout(
        &mut self,
        req: &DaemonRequest,
        timeout: std::time::Duration,
    ) -> Result<DaemonResponse, RequestAttemptError> {
        let mut req_json = serde_json::to_string(req).map_err(|e| {
            RequestAttemptError::not_delivered(IpcError::new(
                IpcErrorCode::ParseError,
                format!("Request serialization failed: {e}"),
            ))
        })?;
        req_json.push('\n');
        let mut sent = 0;
        while sent < req_json.len() {
            match self.writer.write(&req_json.as_bytes()[sent..]).await {
                Ok(0) => {
                    let error = IpcError::new(IpcErrorCode::IoError, "Request write returned zero");
                    return Err(if sent == 0 {
                        RequestAttemptError::not_delivered(error)
                    } else {
                        RequestAttemptError::ambiguous(error)
                    });
                }
                Ok(count) => sent += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let error = IpcError::new(
                        IpcErrorCode::IoError,
                        format!("Request write failed: {error}"),
                    );
                    return Err(if sent == 0 {
                        RequestAttemptError::not_delivered(error)
                    } else {
                        RequestAttemptError::ambiguous(error)
                    });
                }
            }
        }
        self.writer
            .flush()
            .await
            .map_err(|e| RequestAttemptError::from_send_error(e, "flush"))?;
        // A daemon that never answers must not hold the shared connection mutex
        // forever: without a response timeout, one stalled handler on the daemon
        // silently deadlocks every subsequent terminal request in this process.
        let mut line = String::new();
        let read_result = tokio::time::timeout(timeout, self.reader.read_line(&mut line)).await;
        let bytes_read = match read_result {
            Err(_) => {
                return Err(RequestAttemptError::ambiguous(IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Timed out waiting for daemon response ({timeout:?})"),
                )))
            }
            Ok(result) => result.map_err(|e| {
                let error =
                    IpcError::new(IpcErrorCode::IoError, format!("Response read failed: {e}"));
                if line.is_empty() && e.kind() == std::io::ErrorKind::ConnectionReset {
                    RequestAttemptError::peer_closed(error)
                } else {
                    RequestAttemptError::ambiguous(error)
                }
            })?,
        };
        if bytes_read == 0 {
            return Err(RequestAttemptError::peer_closed(IpcError::new(
                IpcErrorCode::IoError,
                "Connection closed by daemon (EOF)",
            )));
        }
        if line.trim().is_empty() {
            return Err(RequestAttemptError::ambiguous(IpcError::new(
                IpcErrorCode::IoError,
                "Connection closed by daemon (EOF)",
            )));
        }

        let resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
            RequestAttemptError::ambiguous(IpcError::new(
                IpcErrorCode::ParseError,
                format!("Response parse failed: {e}"),
            ))
        })?;

        Ok(resp)
    }
}

/// Forwards one attach stream, decoded in the framing its `AttachOk` acknowledged, until the
/// daemon closes it, the receiver is dropped, or the session exits. The attach asked for its
/// history once, so a lag replay's flat history is rebuilt from its segments here.
fn spawn_attach_stream_reader(
    mut reader: BufReader<OwnedReadHalf>,
    write_half: OwnedWriteHalf,
    session_id: String,
    binary: bool,
) -> (
    mpsc::Receiver<DaemonStreamMessage<'static>>,
    tokio::task::JoinHandle<()>,
) {
    use crate::daemon::protocol::{DaemonStreamDecoder, DaemonStreamRead};
    let (tx, rx) = mpsc::channel(256);
    let task = tokio::spawn(async move {
        let _keepalive = write_half;
        let mut decoder = DaemonStreamDecoder::new(binary, session_id);
        loop {
            let read = tokio::select! {
                biased;
                _ = tx.closed() => break,
                read = decoder.read(&mut reader) => read,
            };
            match read {
                Ok(DaemonStreamRead::Message(mut msg)) => {
                    if let DaemonStreamMessage::Lagged {
                        history, segments, ..
                    } = &mut msg
                    {
                        restore_segmented_history(history, segments);
                    }
                    let is_exit = matches!(msg, DaemonStreamMessage::Exit { .. });
                    if tx.send(msg).await.is_err() || is_exit {
                        break;
                    }
                }
                Ok(DaemonStreamRead::Unrecognized) => {}
                Ok(DaemonStreamRead::End) | Err(_) => break,
            }
        }
    });
    (rx, task)
}

/// A daemon grid stream: its frames and the sender for resizes on the same connection.
pub type GridSubscription = (
    mpsc::Receiver<crate::remote::protocol::RemoteGridFrame>,
    mpsc::Sender<(u16, u16)>,
);

pub struct DaemonAttachment {
    pub session_id: String,
    pub epoch: u64,
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    pub gap: Option<ReplayGap>,
    pub history: Bytes,
    pub history_segments: Vec<crate::terminal::output_hub::HistorySegment>,
    pub pty_cols: Option<u16>,
    pub pty_rows: Option<u16>,
    pub remote_generation: Option<u64>,
    pub vt_query_ownership: crate::daemon::protocol::VtQueryOwnership,
    pub messages: mpsc::Receiver<DaemonStreamMessage<'static>>,
    pub stream_task: tokio::task::JoinHandle<()>,
}

/// Pure function determining whether a daemon self-upgrade should be requested.
///
/// Returns `true` only when this binary is strictly NEWER than the running daemon:
/// 1. `daemon_version` is provided and orders BEFORE `own_version` (CalVer package date version).
/// 2. Or, for legacy daemons without version metadata, fallback to `own_mtime > daemon_mtime`.
///
/// The comparison is deliberately asymmetric. A symmetric `!=` made an OLDER client reconnecting
/// to a NEWER daemon request a downgrade, which produced a second handover hop moments after the
/// first and destroyed sessions the first hop had not finished adopting.
pub fn should_request_upgrade(
    daemon_version: Option<&str>,
    own_version: &str,
    daemon_mtime: Option<u64>,
    own_mtime: Option<u64>,
) -> bool {
    if let Some(daemon_ver) = daemon_version {
        return match compare_calver(own_version, daemon_ver) {
            Some(std::cmp::Ordering::Greater) => true,
            Some(_) => false,
            // Unparseable on either side: the strings cannot say which build is newer, and
            // inequality alone would let an older GUI hand a newer daemon's sessions down to its
            // own binary. Only a strictly newer binary on disk may upgrade.
            None => matches!((daemon_mtime, own_mtime), (Some(daemon), Some(own)) if own > daemon),
        };
    }
    match (daemon_mtime, own_mtime) {
        (Some(daemon), Some(own)) => own > daemon,
        _ => false,
    }
}

/// The first daemon version that keeps the sessions it exports alive during a handover.
///
/// Every earlier v5 daemon stopped each exported session's reader in a way its own lifecycle
/// watcher read as "the session ended", then closed those sessions (SIGTERM, then SIGKILL) while
/// the successor was still adopting them. Such a daemon cannot be handed over without losing
/// terminals, so it is replaced only once it has none.
const FIRST_SESSION_PRESERVING_HANDOVER_VERSION: &str = "2026.927.1";

/// Whether replacing a daemon that serves `live_sessions` sessions would lose some of them.
///
/// An idle daemon is always safe to replace. A busy one is safe only when its version provably
/// includes the session-preserving handover; an unknown or unparseable version cannot prove it.
///
/// A version alone is not proof. The 2026.1205.1 handover on 2026-12-06 replaced a
/// `2026.1204.2` daemon that passed this version check and still lost all 14 sessions it served,
/// because no keeper held those PTY masters: `daemon-crash.log` records `no keeper socket at
/// /tmp/ferryx-501/keeper.sock` at that daemon's own start. The successor could not adopt what
/// the predecessor had no keeper to export, so `keeper_live` is required here as well.
pub(crate) fn handover_would_lose_sessions(
    daemon_version: Option<&str>,
    live_sessions: usize,
    keeper_live: bool,
) -> bool {
    if live_sessions == 0 {
        return false;
    }
    // Sessions a keeper holds survive a handover whatever the daemon's version says; sessions held
    // only by this daemon die with it, because only the keeper owns the PTY masters across the
    // process boundary.
    if !keeper_live {
        return true;
    }
    !matches!(
        daemon_version
            .and_then(|version| compare_calver(version, FIRST_SESSION_PRESERVING_HANDOVER_VERSION)),
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
    )
}

/// How a GUI of this plan may ask a running daemon to upgrade (todo 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpgradeRoute {
    /// No control-v1 endpoint: a pre-plan daemon. It is never sent UpgradeBinary or any control
    /// op; it stays the Alive owner until it exits on its own (todo 14).
    LegacyDaemon,
    /// The daemon serves control-v1 but does not list RequestUpgrade and handover-v1 (e.g.
    /// Windows): nothing is requested.
    Unsupported,
    /// The daemon lists RequestUpgrade and handover-v1: stage this build and send RequestUpgrade.
    RequestUpgrade,
}

/// Pure route decision from the daemon's control Hello (None: no control endpoint).
pub(crate) fn upgrade_route(hello: Option<&crate::daemon::control::HelloReply>) -> UpgradeRoute {
    use crate::daemon::control::{HANDOVER_V1_OP, OP_REQUEST_UPGRADE};
    let Some(hello) = hello else {
        return UpgradeRoute::LegacyDaemon;
    };
    let lists = |op: &str| hello.ops.iter().any(|listed| listed == op);
    if lists(OP_REQUEST_UPGRADE) && lists(HANDOVER_V1_OP) {
        UpgradeRoute::RequestUpgrade
    } else {
        UpgradeRoute::Unsupported
    }
}

/// How long a GUI waits before it asks again after an upgrade attempt that could not reach a
/// definitive answer.
const UPGRADE_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

/// Waits before each new RequestUpgrade after a candidate reported the predecessor's HANDOVER_BUSY
/// commit refusal. The predecessor (any version since control-v1, 2026.1213.1 included) refuses a
/// commit while a request it admitted before the commit gate closed is still running after 5 s;
/// a request it forwards to an older generation may legitimately run 15 s (proxy.rs handshake
/// 5 s + reply 10 s). The commit is only retried later, so the GUI's own startup burst and any
/// slow forwarded request have time to finish, and the predecessor is never held in Prepared.
pub(crate) const HANDOVER_BUSY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// How long an accepted RequestUpgrade is watched for its result: the request's 30 s expiry, plus
/// the candidate's abort and the decision record.
pub(crate) const HANDOVER_RESULT_WINDOW: Duration =
    Duration::from_millis(crate::daemon::handover_request::REQUEST_TTL_MS + 30_000);

/// How an upgrade attempt follows up an accepted RequestUpgrade.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UpgradeRetryPolicy {
    /// Delays before each new RequestUpgrade after a HANDOVER_BUSY commit refusal.
    pub busy_retry_delays: &'static [Duration],
    /// How long an accepted RequestUpgrade is watched for its result.
    pub result_window: Duration,
}

impl UpgradeRetryPolicy {
    pub(crate) const PRODUCTION: Self = Self {
        busy_retry_delays: &HANDOVER_BUSY_RETRY_DELAYS,
        result_window: HANDOVER_RESULT_WINDOW,
    };
}

/// The running daemon an upgrade attempt replaces, as its handshake reported it, and this GUI's
/// own binary mtime.
#[derive(Debug, Clone, Default)]
pub(crate) struct StaleDaemon {
    pub version: Option<String>,
    pub mtime_ms: Option<u64>,
    pub own_mtime: Option<u64>,
}

/// What became of an accepted RequestUpgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandoverResult {
    /// The control endpoint now answers as the requested generation.
    TookOver,
    /// The candidate gave up and recorded this structured code (`CandidateOutcome::code`).
    Aborted(String),
    /// Neither within the watch window (e.g. a candidate older than the outcome record).
    Unknown,
}

/// Delay before the next RequestUpgrade, or None to stop. Only the predecessor's busy commit
/// gate is retried, at most `delays.len()` times; any other result ends the attempt.
pub(crate) fn handover_retry_delay(
    result: &HandoverResult,
    retries_done: usize,
    delays: &[Duration],
) -> Option<Duration> {
    match result {
        HandoverResult::Aborted(code) if code == crate::daemon::handover::HANDOVER_BUSY => {
            delays.get(retries_done).copied()
        }
        _ => None,
    }
}

/// Upper bound on a single control-v1 `Hello` probe so a stalled socket during predecessor
/// shutdown cannot hang handover polling past its deadline.
const CONTROL_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const HANDOVER_POLL_INITIAL: Duration = Duration::from_millis(25);
const HANDOVER_POLL_MAX: Duration = Duration::from_millis(250);

/// Connects to `control-v1` in `runtime_dir` and sends `Hello`, bounded by `timeout`.
/// Any connect, protocol, or timeout error returns `None` so callers can keep polling.
async fn probe_control_hello(
    runtime_dir: &Path,
    timeout: Duration,
) -> Option<crate::daemon::control::HelloReply> {
    use crate::daemon::control::{self, ControlConnection, ControlReply, ControlRequest};
    if timeout.is_zero() {
        return None;
    }
    let reply = tokio::time::timeout(timeout, async {
        match control::connect(runtime_dir).await {
            Ok(ControlConnection::Connected(mut client)) => {
                client.call(&ControlRequest::Hello).await.ok()
            }
            _ => None,
        }
    })
    .await
    .ok()
    .flatten();
    match reply {
        Some(ControlReply::Hello(hello)) => Some(hello),
        _ => None,
    }
}

/// Whether the control endpoint in `runtime_dir` answers Hello as `generation_key`.
async fn control_reports_generation(runtime_dir: &Path, generation_key: &str) -> bool {
    probe_control_hello(runtime_dir, CONTROL_PROBE_TIMEOUT)
        .await
        .is_some_and(|hello| hello.generation_key.as_deref() == Some(generation_key))
}

/// Checks for a recorded handover abort code without per-poll heap allocations.
async fn take_handover_abort_code(
    runtime_dir: &std::sync::Arc<Path>,
    generation_key: &std::sync::Arc<str>,
    requested_at_unix_ms: u64,
) -> Result<Option<String>, IpcError> {
    let dir = std::sync::Arc::clone(runtime_dir);
    let key = std::sync::Arc::clone(generation_key);
    crate::ipc::run_blocking(move || {
        Ok(
            crate::daemon::handover_request::take_outcome(&dir, &key, requested_at_unix_ms)
                .map(|outcome| outcome.code),
        )
    })
    .await
}

/// Watches an accepted handover until either the candidate records an abort outcome or the
/// control endpoint answers from a successor PID (`pid != previous_pid`) whose generation key
/// matches (or is unset). Unlike [`await_handover_result`], this also handles same-generation
/// restarts where `generation_key` is unchanged.
pub(crate) async fn await_handover_takeover(
    runtime_dir: &Path,
    generation_key: &str,
    previous_pid: u32,
    requested_at_unix_ms: u64,
    window: Duration,
) -> Result<u32, HandoverResult> {
    let deadline = tokio::time::Instant::now() + window;
    let shared_dir: std::sync::Arc<Path> = std::sync::Arc::from(runtime_dir);
    let shared_key: std::sync::Arc<str> = std::sync::Arc::from(generation_key);
    let mut poll_delay = HANDOVER_POLL_INITIAL;

    loop {
        match take_handover_abort_code(&shared_dir, &shared_key, requested_at_unix_ms).await {
            Ok(Some(code)) => return Err(HandoverResult::Aborted(code)),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Could not read the handover outcome"),
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if let Some(hello) =
            probe_control_hello(runtime_dir, remaining.min(CONTROL_PROBE_TIMEOUT)).await
        {
            let generation_matches = hello
                .generation_key
                .as_deref()
                .is_none_or(|key| key == generation_key);
            if hello.pid != 0 && hello.pid != previous_pid && generation_matches {
                return Ok(hello.pid);
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(HandoverResult::Unknown);
        }
        tokio::time::sleep(poll_delay.min(remaining)).await;
        poll_delay = (poll_delay * 2).min(HANDOVER_POLL_MAX);
    }
}

/// Watches an accepted RequestUpgrade until the candidate recorded an outcome or the control
/// endpoint answers as `generation_key`, polling with adaptive backoff for at most `window`.
pub(crate) async fn await_handover_result(
    runtime_dir: &Path,
    generation_key: &str,
    requested_at_unix_ms: u64,
    window: Duration,
) -> HandoverResult {
    let deadline = tokio::time::Instant::now() + window;
    let shared_dir: std::sync::Arc<Path> = std::sync::Arc::from(runtime_dir);
    let shared_key: std::sync::Arc<str> = std::sync::Arc::from(generation_key);
    let mut poll_delay = Duration::from_millis(50);

    loop {
        match take_handover_abort_code(&shared_dir, &shared_key, requested_at_unix_ms).await {
            Ok(Some(code)) => return HandoverResult::Aborted(code),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Could not read the handover outcome"),
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if let Some(hello) =
            probe_control_hello(runtime_dir, remaining.min(CONTROL_PROBE_TIMEOUT)).await
        {
            if hello.generation_key.as_deref() == Some(generation_key) {
                return HandoverResult::TookOver;
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return HandoverResult::Unknown;
        }
        tokio::time::sleep(poll_delay.min(remaining)).await;
        poll_delay = (poll_delay * 2).min(Duration::from_millis(500));
    }
}

/// How long a local write or resize refused with HANDOVER_BUSY is retried. The refusal is given
/// only while a handover commit is decided, and nothing was written. The commit may hold that
/// gate for its whole in-flight drain, so a shorter budget would fail keystrokes the commit
/// would have let through.
const HANDOVER_BUSY_RETRY_BUDGET: Duration =
    crate::daemon::handover::COMMIT_DRAIN_DEADLINE.saturating_add(Duration::from_secs(1));

/// The error a daemon `Error` reply to a local write or resize is reported as. The daemon's code
/// is kept; a HANDOVER_BUSY refusal is marked retryable with nothing written.
fn local_control_error(message: String, code: Option<String>) -> IpcError {
    match code.as_deref() {
        Some(crate::daemon::handover::HANDOVER_BUSY) => IpcError::new(
            IpcErrorCode::from_code_str(crate::daemon::handover::HANDOVER_BUSY),
            message,
        )
        .with_details(json!({ "inputWritten": false, "kind": "busy" })),
        Some(code) => IpcError::new(IpcErrorCode::from_code_str(code), message),
        None => IpcError::new(IpcErrorCode::InternalError, message),
    }
}

fn is_handover_busy(response: &DaemonResponse) -> bool {
    matches!(
        response,
        DaemonResponse::Error { code: Some(code), .. } if code == crate::daemon::handover::HANDOVER_BUSY
    )
}

/// Result of [`request_upgrade_via_control`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControlUpgradeOutcome {
    /// Pre-plan daemon: nothing was sent to it.
    LegacyDaemonLeftAlone,
    /// The daemon does not offer a handover upgrade; only Hello was sent.
    Unsupported,
    /// RequestUpgrade accepted: the successor generation job was started as a handover candidate.
    /// The commit is decided later between that candidate and this daemon.
    Accepted {
        /// The staged generation the candidate runs.
        generation_key: String,
        /// When RequestUpgrade was sent, to tell this attempt's candidate outcome from older ones.
        requested_at_unix_ms: u64,
    },
    /// RequestUpgrade answered with this failure code; the daemon keeps serving.
    Refused(String),
}

/// Sends an upgrade request only through the control channel in `runtime_dir` (todo 8): Hello
/// first, then, when the daemon lists RequestUpgrade and handover-v1, `stage` this build and send
/// RequestUpgrade { staged_executable, generation_key }. A daemon without a control endpoint gets
/// no frame at all, and the data protocol's UpgradeBinary is never used.
pub(crate) async fn request_upgrade_via_control<F, Fut>(
    runtime_dir: &Path,
    stage: F,
) -> Result<ControlUpgradeOutcome, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>>,
{
    use crate::daemon::control::{self, ControlConnection, ControlReply, ControlRequest};
    let mut client = match control::connect(runtime_dir).await {
        Ok(ControlConnection::Missing) => return Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone),
        Ok(ControlConnection::Connected(client)) => client,
        Err(error) => return Err(format!("control connect failed: {error}")),
    };
    let hello = match client.call(&ControlRequest::Hello).await {
        Ok(ControlReply::Hello(hello)) => hello,
        Ok(other) => return Err(format!("unexpected control Hello reply: {other:?}")),
        Err(error) => return Err(format!("control Hello failed: {error}")),
    };
    match upgrade_route(Some(&hello)) {
        UpgradeRoute::LegacyDaemon => return Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone),
        UpgradeRoute::Unsupported => return Ok(ControlUpgradeOutcome::Unsupported),
        UpgradeRoute::RequestUpgrade => {}
    }
    send_request_upgrade_on_client(&mut client, stage).await
}

async fn send_request_upgrade_on_client<F, Fut>(
    client: &mut crate::daemon::control::ControlClient,
    stage: F,
) -> Result<ControlUpgradeOutcome, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>>,
{
    use crate::daemon::control::{ControlReply, ControlRequest};
    let staged = stage().await?;
    let generation_key = staged.key;
    let request = ControlRequest::RequestUpgrade {
        staged_executable: staged.executable.to_string_lossy().into_owned(),
        generation_key: Some(generation_key.clone()),
    };
    let requested_at_unix_ms = crate::daemon::owner_admission::unix_now_ms();
    match client.call(&request).await {
        Ok(ControlReply::UpgradeAccepted) => Ok(ControlUpgradeOutcome::Accepted {
            generation_key,
            requested_at_unix_ms,
        }),
        Ok(ControlReply::Failed(failure)) => Ok(ControlUpgradeOutcome::Refused(failure.code)),
        Ok(other) => Err(format!("unexpected RequestUpgrade reply: {other:?}")),
        Err(error) => Err(format!("RequestUpgrade failed: {error}")),
    }
}

/// Stages this executable's daemon runtime (todo 3) for a RequestUpgrade.
pub(crate) async fn stage_own_runtime(
) -> Result<crate::daemon::runtime_stage::StagedRuntime, String> {
    let root = crate::daemon::server::daemon_runtime_root()
        .ok_or_else(|| "Cannot determine the daemon runtime directory".to_string())?;
    let exe =
        std::env::current_exe().map_err(|e| format!("Failed to get current exe path: {e}"))?;
    #[cfg(unix)]
    let exe = crate::daemon::supervisor_linux::daemon_executable(
        std::env::var_os("APPIMAGE").as_deref(),
        &exe,
    );
    crate::daemon::runtime_stage::stage_runtime_blocking(root, exe)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(all(test, unix))]
mod control_upgrade_route_tests {
    use super::*;
    use crate::daemon::control::HelloReply;

    fn hello(ops: &[&str]) -> HelloReply {
        HelloReply {
            daemon_version: "2026.1013.2".into(),
            protocol_version: DAEMON_PROTOCOL_VERSION,
            pid: 1,
            start_time: 1,
            generation_key: None,
            epoch: 1,
            ops: ops.iter().map(|op| op.to_string()).collect(),
        }
    }

    #[test]
    fn upgrade_route_requires_request_upgrade_and_handover_v1() {
        assert_eq!(upgrade_route(None), UpgradeRoute::LegacyDaemon);
        assert_eq!(
            upgrade_route(Some(&hello(&["Hello", "RequestUpgrade", "handover-v1"]))),
            UpgradeRoute::RequestUpgrade
        );
        assert_eq!(
            upgrade_route(Some(&hello(&["Hello", "RequestUpgrade"]))),
            UpgradeRoute::Unsupported,
            "a daemon without handover-v1 (Windows) is never asked to hand over"
        );
        assert_eq!(
            upgrade_route(Some(&hello(&["Hello", "handover-v1"]))),
            UpgradeRoute::Unsupported
        );
    }

    /// A pre-plan daemon publishes only its data socket. The new GUI must send it nothing: no
    /// UpgradeBinary on the data socket and no control op, and it must not even stage a runtime.
    #[tokio::test]
    async fn legacy_daemon_without_control_endpoint_is_sent_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::os::unix::net::UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
        data.set_nonblocking(true).unwrap();
        let staged = std::sync::atomic::AtomicBool::new(false);
        let staged_flag = &staged;
        let outcome = request_upgrade_via_control(dir.path(), move || async move {
            staged_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Err::<crate::daemon::runtime_stage::StagedRuntime, String>("must not stage".into())
        })
        .await
        .unwrap();
        assert_eq!(outcome, ControlUpgradeOutcome::LegacyDaemonLeftAlone);
        assert!(
            !staged.load(std::sync::atomic::Ordering::SeqCst),
            "no runtime is staged for a legacy daemon"
        );
        match data.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => {
                panic!("the legacy daemon's data socket must receive no connection: {other:?}")
            }
        }
    }

    /// A stale same-protocol pre-plan daemon (maybe_trigger_upgrade_if_stale's case) is reached
    /// through upgrade_binary as well: the client answers UpgradeUnsupported and the data socket
    /// sees no connection, so UpgradeBinary is never sent.
    #[tokio::test]
    async fn upgrade_binary_never_sends_upgrade_binary_to_a_legacy_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let data = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        data.set_nonblocking(true).unwrap();
        let client = DaemonClient::new_with_socket(socket);
        let response = client.upgrade_binary().await.unwrap();
        assert!(
            matches!(response, DaemonResponse::UpgradeUnsupported),
            "{response:?}"
        );
        match data.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("UpgradeBinary must not reach a legacy daemon: {other:?}"),
        }
    }

    /// A control daemon that lists no handover op gets Hello only, never RequestUpgrade.
    #[tokio::test]
    async fn control_daemon_without_handover_v1_gets_hello_only() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(
            dir.path().join(crate::daemon::control::CONTROL_SOCKET_FILE),
        )
        .unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut ops = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let request = crate::daemon::control::decode_request(&line).unwrap();
                ops.push(request.op().to_string());
                let reply = crate::daemon::control::ControlReply::Hello(hello(&[
                    "Hello",
                    "RequestUpgrade",
                ]));
                let frame =
                    crate::daemon::control::to_line(&crate::daemon::control::encode_reply(&reply));
                write.write_all(frame.as_bytes()).await.unwrap();
            }
            ops
        });
        let outcome = request_upgrade_via_control(dir.path(), || async {
            Err::<crate::daemon::runtime_stage::StagedRuntime, String>("must not stage".into())
        })
        .await
        .unwrap();
        assert_eq!(outcome, ControlUpgradeOutcome::Unsupported);
        let ops = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ops, vec!["Hello".to_string()]);
    }

    /// `await_handover_takeover` detects a successor PID quickly even when `generation_key` is
    /// unchanged (same-generation restart), while ignoring replies from `previous_pid` or an
    /// unrelated generation.
    #[tokio::test]
    async fn await_handover_takeover_detects_successor_pid_for_same_generation() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(
            dir.path().join(crate::daemon::control::CONTROL_SOCKET_FILE),
        )
        .unwrap();
        let server = tokio::spawn(async move {
            let replies = [
                // 1. Predecessor still answering
                (1001u32, Some("gen-same".to_string())),
                // 2. Unrelated generation must not satisfy the wait
                (2002u32, Some("gen-other".to_string())),
                // 3. Real successor with matching generation_key
                (3003u32, Some("gen-same".to_string())),
            ];
            for (pid, generation_key) in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(read).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let _ = crate::daemon::control::decode_request(&line).unwrap();
                    let mut h = hello(&["Hello", "RequestUpgrade", "handover-v1"]);
                    h.pid = pid;
                    h.generation_key = generation_key;
                    let reply = crate::daemon::control::ControlReply::Hello(h);
                    let frame = crate::daemon::control::to_line(
                        &crate::daemon::control::encode_reply(&reply),
                    );
                    write.write_all(frame.as_bytes()).await.unwrap();
                }
            }
        });

        let started = tokio::time::Instant::now();
        let new_pid = await_handover_takeover(
            dir.path(),
            "gen-same",
            1001,
            u64::MAX,
            Duration::from_secs(3),
        )
        .await
        .expect("successor PID should be detected");
        assert_eq!(new_pid, 3003);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "adaptive polling should detect fast takeover well under 500ms (took {:?})",
            started.elapsed()
        );
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    /// `await_handover_takeover` respects its deadline and returns `Unknown` when no successor
    /// ever takes over (including when a control socket stalls without replying).
    #[tokio::test]
    async fn await_handover_takeover_respects_deadline_on_stalled_control_socket() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::UnixListener::bind(
            dir.path().join(crate::daemon::control::CONTROL_SOCKET_FILE),
        )
        .unwrap();
        let _stall_server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let started = tokio::time::Instant::now();
        let err = await_handover_takeover(
            dir.path(),
            "gen-stall",
            1001,
            u64::MAX,
            Duration::from_millis(120),
        )
        .await
        .expect_err("stalled socket must time out");
        assert_eq!(err, HandoverResult::Unknown);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stalled control probe must be bounded by window deadline (took {:?})",
            started.elapsed()
        );
    }
}

/// Orders two CalVer strings (`YYYY.MDD.N`) numerically per dot-separated component.
/// Returns `None` when either side is not fully numeric, so callers can pick their own fallback.
fn compare_calver(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    let parse = |value: &str| -> Option<Vec<u64>> {
        value
            .split('.')
            .map(|part| part.parse::<u64>().ok())
            .collect()
    };
    let (left_parts, right_parts) = (parse(left)?, parse(right)?);
    let width = left_parts.len().max(right_parts.len());
    for index in 0..width {
        let l = left_parts.get(index).copied().unwrap_or(0);
        let r = right_parts.get(index).copied().unwrap_or(0);
        if l != r {
            return Some(l.cmp(&r));
        }
    }
    Some(std::cmp::Ordering::Equal)
}

pub(crate) fn parse_attach_error_response(
    message: String,
    code: Option<String>,
    details: Option<serde_json::Value>,
    session_id: &str,
) -> IpcError {
    if let Some(ref c) = code {
        if c == "SESSION_NOT_FOUND" {
            let details = details.unwrap_or_else(|| {
                serde_json::json!({
                    "source": "daemon_attach",
                    "kind": "session_not_found",
                    "sessionId": session_id,
                })
            });
            return IpcError::new(IpcErrorCode::SessionNotFound, message).with_details(details);
        } else {
            let ipc_code = IpcErrorCode::from_code_str(c);
            let mut err = IpcError::new(ipc_code, message);
            if let Some(d) = details {
                err = err.with_details(d);
            }
            return err;
        }
    }

    // Backward tolerance: older daemons without structured wire error responses
    // fall back to matching legacy string prefixes. Kept strictly for backward
    // compatibility with unversioned daemons.
    let is_session_not_found = (message
        .strip_prefix("Session '")
        .and_then(|m| m.strip_suffix("' not found"))
        .is_some_and(|id| id == session_id))
        || (message
            .strip_prefix("PTY session '")
            .and_then(|m| m.strip_suffix("' not found"))
            .is_some_and(|id| id == session_id));

    if is_session_not_found {
        IpcError::new(IpcErrorCode::SessionNotFound, message).with_details(serde_json::json!({
            "source": "daemon_attach",
            "kind": "session_not_found",
            "sessionId": session_id,
        }))
    } else {
        IpcError::new(IpcErrorCode::InternalError, message)
    }
}

struct ClientQueuePermits {
    allocated_entries: usize,
    allocated_bytes: usize,
}

const CLIENT_MAX_PENDING_OPERATIONS: usize = 17;
const CLIENT_MAX_PENDING_BYTES: usize = 256 * 1024;

struct RemoteSessionSlot {
    connection: Mutex<Option<ActiveConnection>>,
    permits: parking_lot::Mutex<ClientQueuePermits>,
    active_refs: std::sync::atomic::AtomicUsize,
    closed: std::sync::atomic::AtomicBool,
}

struct LocalSessionSlot {
    connection: Mutex<Option<ActiveConnection>>,
    active_refs: std::sync::atomic::AtomicUsize,
    closed: std::sync::atomic::AtomicBool,
}

const SPAWN_CONNECTION_POOL_SIZE: usize = 6;

struct SpawnConnectionPool {
    permits: tokio::sync::Semaphore,
    idle: parking_lot::Mutex<Vec<ActiveConnection>>,
    generation: std::sync::atomic::AtomicU64,
}

impl SpawnConnectionPool {
    fn new() -> Self {
        Self {
            permits: tokio::sync::Semaphore::new(SPAWN_CONNECTION_POOL_SIZE),
            idle: parking_lot::Mutex::new(Vec::new()),
            generation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn current_generation(&self) -> u64 {
        let _guard = self.idle.lock();
        self.generation.load(Ordering::Acquire)
    }

    fn take_idle(&self) -> (Option<ActiveConnection>, u64) {
        let mut idle = self.idle.lock();
        let generation = self.generation.load(Ordering::Acquire);
        (idle.pop(), generation)
    }

    fn put_idle(&self, conn: ActiveConnection, checkout_generation: u64) {
        let mut idle = self.idle.lock();
        if self.generation.load(Ordering::Acquire) == checkout_generation
            && idle.len() < SPAWN_CONNECTION_POOL_SIZE
        {
            idle.push(conn);
        }
    }

    fn clear(&self) {
        let mut idle = self.idle.lock();
        self.generation.fetch_add(1, Ordering::AcqRel);
        idle.clear();
    }

    #[cfg(test)]
    fn idle_len(&self) -> usize {
        self.idle.lock().len()
    }
}

/// A daemon epoch and the capability set its handshake advertised.
type EpochCapabilities = (u64, Vec<String>);

#[derive(Clone)]
pub struct DaemonClient {
    socket_path: PathBuf,
    connection: Arc<Mutex<Option<ActiveConnection>>>,
    interactive_connection: Arc<Mutex<Option<ActiveConnection>>>,
    /// Bounded pool of spawn-only connections so concurrent terminal spawns (such as
    /// `cmd_terminal_spawn_batch`) execute in parallel without queuing behind slow
    /// general requests on `connection` or behind one another.
    spawn_connections: Arc<SpawnConnectionPool>,
    remote_connections: Arc<parking_lot::Mutex<HashMap<String, Arc<RemoteSessionSlot>>>>,
    local_connections: Arc<parking_lot::Mutex<HashMap<String, Arc<LocalSessionSlot>>>>,
    epoch: Arc<parking_lot::RwLock<Option<u64>>>,
    /// The capability set of the daemon epoch this client last handshook with, as
    /// `(epoch, capabilities)`. A capability check answers from it without the shared
    /// `connection` lock, so a paste never queues behind an unrelated in-flight request.
    capability_cache: Arc<parking_lot::RwLock<Option<EpochCapabilities>>>,
    upgrade_requested: Arc<AtomicBool>,
    /// Set when an upgrade attempt ended transiently: the latch was released, and no new attempt
    /// is admitted before this instant.
    upgrade_retry_after: Arc<parking_lot::Mutex<Option<std::time::Instant>>>,
    /// Sessions classified local, keyed by session id, with the daemon epoch they were classified
    /// under. An entry is valid only while the client still talks to that epoch.
    local_control_verified: Arc<parking_lot::Mutex<HashMap<String, u64>>>,
    spawn_lock: Arc<Mutex<()>>,
    /// `Some(wait)`: only talk to a daemon that already owns the endpoint, waiting up to `wait`
    /// for it to publish. Such a client never starts a daemon, never requests an upgrade and
    /// reports a protocol mismatch without acting on it (CLI probes such as `remote status`).
    existing_only: Option<Duration>,
}

impl Default for DaemonClient {
    fn default() -> Self {
        Self::new()
    }
}

impl DaemonClient {
    pub fn new() -> Self {
        Self {
            socket_path: Self::resolve_default_socket_path(),
            connection: Arc::new(Mutex::new(None)),
            interactive_connection: Arc::new(Mutex::new(None)),
            spawn_connections: Arc::new(SpawnConnectionPool::new()),
            remote_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            local_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            epoch: Arc::new(parking_lot::RwLock::new(None)),
            capability_cache: Arc::new(parking_lot::RwLock::new(None)),
            upgrade_requested: Arc::new(AtomicBool::new(false)),
            upgrade_retry_after: Arc::new(parking_lot::Mutex::new(None)),
            local_control_verified: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            spawn_lock: Arc::new(Mutex::new(())),
            existing_only: None,
        }
    }

    pub fn new_with_socket(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            connection: Arc::new(Mutex::new(None)),
            interactive_connection: Arc::new(Mutex::new(None)),
            spawn_connections: Arc::new(SpawnConnectionPool::new()),
            remote_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            local_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            epoch: Arc::new(parking_lot::RwLock::new(None)),
            capability_cache: Arc::new(parking_lot::RwLock::new(None)),
            upgrade_requested: Arc::new(AtomicBool::new(false)),
            upgrade_retry_after: Arc::new(parking_lot::Mutex::new(None)),
            local_control_verified: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            spawn_lock: Arc::new(Mutex::new(())),
            existing_only: None,
        }
    }

    /// A client of the daemon that already owns this machine's endpoint; see `existing_only`.
    pub fn existing_only(wait: Duration) -> Self {
        Self::existing_only_at(Self::resolve_default_socket_path(), wait)
    }

    /// [`Self::existing_only`] against an explicit endpoint.
    pub fn existing_only_at(socket_path: PathBuf, wait: Duration) -> Self {
        Self {
            existing_only: Some(wait),
            ..Self::new_with_socket(socket_path)
        }
    }

    /// A paste owns its connection slots until its final chunk completes. Key input
    /// must not wait for that chunk's reply on the ordinary per-session socket.
    pub(crate) fn paste_client(&self) -> Self {
        Self {
            local_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            remote_connections: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            ..self.clone()
        }
    }

    pub async fn invalidate_cached_connections(&self) {
        *self.connection.lock().await = None;
        *self.interactive_connection.lock().await = None;
        *self.capability_cache.write() = None;
        self.spawn_connections.clear();
        self.local_connections.lock().clear();
        self.remote_connections.lock().clear();
        self.local_control_verified.lock().clear();
    }

    async fn split_connect_until(
        &self,
        identity: Option<&SplitIdentity>,
        deadline: tokio::time::Instant,
        require_capability: bool,
    ) -> Result<(ActiveConnection, u64, Option<u64>), IpcError> {
        let path = self.socket_path.clone();
        let (credential, endpoint) = split_until(
            deadline,
            identity,
            "connect",
            SplitDelivery::NotSent,
            async {
                crate::ipc::run_blocking(move || {
                    Self::validate_existing_socket_path(&path)?;
                    let credential = read_transport_token_for(&path);
                    #[cfg(unix)]
                    let endpoint = path;
                    #[cfg(not(unix))]
                    let endpoint = {
                        let port = fs::read_to_string(&path).map_err(|error| {
                            IpcError::new(IpcErrorCode::IoError, error.to_string())
                        })?;
                        let port: u16 =
                            port.trim()
                                .parse()
                                .map_err(|error: std::num::ParseIntError| {
                                    IpcError::new(IpcErrorCode::ParseError, error.to_string())
                                })?;
                        std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port)
                    };
                    Ok((credential, endpoint))
                })
                .await
            },
        )
        .await?;
        let stream = split_until(
            deadline,
            identity,
            "connect",
            SplitDelivery::NotSent,
            async {
                DaemonStream::connect(endpoint)
                    .await
                    .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.to_string()))
            },
        )
        .await?;
        let (reader, writer) = stream.into_split();
        let mut connection = ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(reader),
            writer,
        };
        let response = split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: credential,
            },
            identity,
            deadline,
            true,
        )
        .await?;
        match response {
            DaemonResponse::HandshakeOk {
                version,
                epoch,
                capabilities,
                admission_time_unix_ms,
                ..
            } if version == DAEMON_PROTOCOL_VERSION => {
                if require_capability
                    && (!capabilities
                        .iter()
                        .any(|value| value == LOCAL_SPLIT_LIFECYCLE_CAPABILITY)
                        || admission_time_unix_ms.is_none())
                {
                    return Err(split_transport_error(
                        IpcError::new(
                            IpcErrorCode::UnsupportedCapability,
                            "Daemon does not support local split lifecycle",
                        ),
                        identity,
                        "handshake",
                        SplitDelivery::NotSent,
                    ));
                }
                connection.capabilities = capabilities;
                Ok((connection, epoch, admission_time_unix_ms))
            }
            DaemonResponse::HandshakeOk { version, .. } => Err(split_transport_error(
                daemon_protocol_mismatch_error(DAEMON_PROTOCOL_VERSION, version),
                identity,
                "handshake",
                SplitDelivery::NotSent,
            )),
            DaemonResponse::ProtocolMismatch {
                expected_version,
                received_version,
            } => Err(split_transport_error(
                daemon_protocol_mismatch_error(expected_version, received_version),
                identity,
                "handshake",
                SplitDelivery::NotSent,
            )),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(split_transport_error(
                    error,
                    identity,
                    "handshake",
                    SplitDelivery::NotSent,
                ))
            }
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected handshake response"),
                identity,
                "handshake",
                SplitDelivery::NotSent,
            )),
        }
    }

    pub async fn prepare_local_split_until(
        &self,
        request_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<SplitIdentity, IpcError> {
        let (_connection, epoch, admission_time) =
            self.split_connect_until(None, deadline, true).await?;
        let expires_at_unix_ms = admission_time
            .and_then(|time| time.checked_add(LOCAL_SPLIT_VALIDITY_MS))
            .ok_or_else(|| IpcError::internal("Invalid daemon admission clock"))?;
        Ok(SplitIdentity {
            request_id: request_id.into(),
            origin_epoch: epoch.to_string(),
            expires_at_unix_ms,
        })
    }

    async fn split_request_until(
        &self,
        mut request: DaemonRequest,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonResponse, IpcError> {
        let (mut connection, epoch, _) = self
            .split_connect_until(Some(identity), deadline, true)
            .await?;
        if let DaemonRequest::Spawn {
            local_split: Some(envelope),
            ..
        } = &mut request
        {
            if envelope.origin_epoch != epoch {
                return Err(split_transport_error(
                    IpcError::new(
                        IpcErrorCode::SpawnEpochChanged,
                        "Daemon epoch changed before Create",
                    ),
                    Some(identity),
                    "beforeWrite",
                    SplitDelivery::NotSent,
                ));
            }
            envelope.remaining_ms = u64::try_from(
                deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);
        }
        let response = split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &request,
            Some(identity),
            deadline,
            false,
        )
        .await?;
        match response {
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(split_transport_error(
                    error,
                    Some(identity),
                    "response",
                    SplitDelivery::Confirmed,
                ))
            }
            response => Ok(response),
        }
    }

    pub async fn describe_session_until(
        &self,
        session_id: &str,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSessionDetails, IpcError> {
        match self
            .split_request_until(
                DaemonRequest::DescribeSession {
                    session_id: session_id.into(),
                },
                identity,
                deadline,
            )
            .await?
        {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected describe response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    /// Split preparation registers its workspace over a dedicated connection, so an unrelated
    /// request queued on the shared general connection cannot consume the split's stage budget.
    pub async fn register_workspace_until(
        &self,
        workspace_id: &str,
        repo_root: &str,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<(), IpcError> {
        match self
            .split_request_until(
                DaemonRequest::RegisterWorkspace {
                    workspace_id: workspace_id.into(),
                    repo_root: repo_root.into(),
                },
                identity,
                deadline,
            )
            .await?
        {
            DaemonResponse::RegisterWorkspaceOk => Ok(()),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected register workspace response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    pub async fn describe_session_bounded_until(
        &self,
        session_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSessionDetails, IpcError> {
        let (mut connection, _, _) = self.split_connect_until(None, deadline, false).await?;
        match split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &DaemonRequest::DescribeSession {
                session_id: session_id.into(),
            },
            None,
            deadline,
            false,
        )
        .await?
        {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::internal("Unexpected bounded describe response")),
        }
    }

    pub async fn create_local_split_until(
        &self,
        prepared: &PreparedLocalSplit,
        deadline: tokio::time::Instant,
    ) -> Result<DaemonSpawnResult, IpcError> {
        let identity = &prepared.identity;
        let origin_epoch = identity.origin_epoch.parse::<u64>().map_err(|_| {
            IpcError::new(IpcErrorCode::InvalidArgument, "Invalid split origin epoch")
        })?;
        match self.local_split_status_until(identity, deadline).await? {
            SplitOperationResult::Created {
                session_id,
                daemon_epoch,
                session,
                ..
            } => {
                // A recorded creation answers this request only when it was created from the SAME
                // parameters. Returning it unconditionally made the journal's fingerprint check
                // unreachable for a reused identity: this path short-circuits before the daemon
                // ever compares fingerprints, so a conflicting-fingerprint request was answered
                // with the other request's session instead of being rejected. Measured:
                // `conflictRejected=0` with all eight conflicting requests settling onto one
                // session. A true duplicate still matches every field and keeps its idempotent
                // answer; only a genuine mismatch is a conflict.
                //
                // `cwd` is deliberately not compared: the daemon records the canonicalized path
                // while `prepared.cwd` is the pre-canonicalization string, so a textual compare
                // would reject honest duplicates on Windows (`\\?\` prefixes).
                let geometry_differs =
                    session.cols != prepared.cols || session.rows != prepared.rows;
                let workspace_differs = session
                    .workspace_id
                    .as_deref()
                    .is_some_and(|recorded| recorded != prepared.workspace_id);
                let worktree_differs = session.worktree != prepared.worktree;
                if geometry_differs || workspace_differs || worktree_differs {
                    return Err(IpcError::spawn_request_conflict(
                        "Split request identity was reused with different parameters",
                    ));
                }
                return Ok(DaemonSpawnResult {
                    session_id,
                    epoch: daemon_epoch,
                    session: *session,
                });
            }
            SplitOperationResult::Absent { can_create: true } => {}
            operation => {
                let error = match operation {
                    SplitOperationResult::Cancelled => IpcError::spawn_cancelled("Split request was cancelled"),
                    SplitOperationResult::Absent { can_create: false } => IpcError::spawn_request_expired("Split identity expired; prepare a new request"),
                    SplitOperationResult::Failed { error, .. } => error,
                    _ => IpcError::new(IpcErrorCode::OperationOutcomeUnknown, "Split publication requires status reconciliation; do not create another request"),
                };
                return Err(error);
            }
        }
        let request = DaemonRequest::Spawn {
            client_request_id: identity.request_id.clone(),
            workspace_id: prepared.workspace_id.clone(),
            worktree: prepared.worktree.clone(),
            cwd: Some(prepared.cwd.clone()),
            cols: prepared.cols,
            rows: prepared.rows,
            shell: prepared.shell.clone(),
            startup: None,
            session_id: None,
            local_split: Some(LocalSplitEnvelope {
                origin_epoch,
                expires_at_unix_ms: identity.expires_at_unix_ms,
                remaining_ms: 0,
            }),
        };
        match self
            .split_request_until(request, identity, deadline)
            .await?
        {
            DaemonResponse::SpawnOk {
                session_id,
                epoch,
                session,
            } => Ok(DaemonSpawnResult {
                session_id,
                epoch,
                session,
            }),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected Create response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    pub async fn local_split_status_until(
        &self,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<SplitOperationResult, IpcError> {
        let origin_epoch = identity.origin_epoch.parse::<u64>().map_err(|_| {
            IpcError::new(IpcErrorCode::InvalidArgument, "Invalid split origin epoch")
        })?;
        let request = DaemonRequest::SpawnOperationStatus {
            client_request_id: identity.request_id.clone(),
            origin_epoch,
            expires_at_unix_ms: identity.expires_at_unix_ms,
        };
        self.local_split_operation_until(request, identity, deadline)
            .await
    }

    pub async fn cancel_local_split_until(
        &self,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<SplitOperationResult, IpcError> {
        let origin_epoch = identity.origin_epoch.parse::<u64>().map_err(|_| {
            IpcError::new(IpcErrorCode::InvalidArgument, "Invalid split origin epoch")
        })?;
        let request = DaemonRequest::CancelSpawnOperation {
            client_request_id: identity.request_id.clone(),
            origin_epoch,
            expires_at_unix_ms: identity.expires_at_unix_ms,
        };
        self.local_split_operation_until(request, identity, deadline)
            .await
    }

    async fn local_split_operation_until(
        &self,
        request: DaemonRequest,
        identity: &SplitIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<SplitOperationResult, IpcError> {
        match self
            .split_request_until(request, identity, deadline)
            .await?
        {
            DaemonResponse::SpawnOperationOk { operation } => Ok(operation),
            _ => Err(split_transport_error(
                IpcError::internal("Unexpected operation response"),
                Some(identity),
                "response",
                SplitDelivery::Ambiguous,
            )),
        }
    }

    pub async fn attach_until(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        deadline: tokio::time::Instant,
        control_only: bool,
    ) -> Result<DaemonAttachment, IpcError> {
        let (mut connection, _, _) = self.split_connect_until(None, deadline, false).await?;
        let response = split_exchange_until(
            &mut connection.reader,
            &mut connection.writer,
            &DaemonRequest::Attach {
                session_id: session_id.into(),
                after_sequence,
                control_only,
                binary_output: true,
                handles_vt_queries: false,
                history_as_segments: true,
            },
            None,
            deadline,
            false,
        )
        .await?;
        split_until(
            deadline,
            None,
            "attachInstall",
            SplitDelivery::Confirmed,
            async { Ok(()) },
        )
        .await?;
        Self::attachment_from_response(session_id, response, connection.reader, connection.writer)
    }

    fn attachment_from_response(
        session_id: &str,
        attach_resp: DaemonResponse,
        reader: BufReader<OwnedReadHalf>,
        write_half: OwnedWriteHalf,
    ) -> Result<DaemonAttachment, IpcError> {
        match attach_resp {
            DaemonResponse::AttachOk {
                epoch,
                session_id: resp_session_id,
                start_sequence,
                end_sequence,
                gap,
                mut history,
                pty_cols,
                pty_rows,
                mut history_segments,
                remote_generation,
                binary_output,
                vt_query_ownership,
            } => {
                restore_segmented_history(&mut history, &mut history_segments);
                if resp_session_id != session_id {
                    return Err(IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        "Attach response session mismatch",
                    ));
                }
                let segments = history_segments
                    .into_iter()
                    .map(|wire| crate::terminal::output_hub::HistorySegment {
                        cols: wire.cols,
                        rows: wire.rows,
                        bytes: wire.bytes.to_vec(),
                    })
                    .collect();

                let (rx, task) = spawn_attach_stream_reader(
                    reader,
                    write_half,
                    resp_session_id.clone(),
                    binary_output,
                );

                Ok(DaemonAttachment {
                    session_id: resp_session_id,
                    epoch,
                    start_sequence,
                    end_sequence,
                    gap,
                    history,
                    history_segments: segments,
                    pty_cols,
                    pty_rows,
                    remote_generation,
                    vt_query_ownership,
                    messages: rx,
                    stream_task: task,
                })
            }
            DaemonResponse::Error {
                message,
                code,
                details,
            } => Err(parse_attach_error_response(
                message, code, details, session_id,
            )),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response for attach",
            )),
        }
    }

    /// Upper bound on a single JSON-line `DaemonRequest` sent to the local daemon for paired-host
    /// operations. Covers the largest valid paired-host request body (`EXCHANGE_BODY_MAX` = 2 MiB
    /// for `SupervisorPeerMemorySync`, plus `MACHINE_JSON_MAX_BYTES` = 64 KiB for chunked uploads
    /// like `PasteUploadChunk` where 32 KiB raw bytes base64-encode to ~44 KiB) with envelope room.
    const PAIRED_HOST_REQUEST_LIMIT: usize = ferryx_hub::sync::EXCHANGE_BODY_MAX + 64 * 1024;

    /// Upper bound on a single JSON-line `DaemonResponse` read back from the local daemon for
    /// paired-host operations. Covers both `SUPERVISOR_READ_JSON_MAX_BYTES` and
    /// `EXCHANGE_BODY_MAX` (2 MiB each) with envelope room.
    const PAIRED_HOST_RESPONSE_LIMIT: usize = {
        let max_body = if crate::remote::machine_protocol::SUPERVISOR_READ_JSON_MAX_BYTES
            > ferryx_hub::sync::EXCHANGE_BODY_MAX
        {
            crate::remote::machine_protocol::SUPERVISOR_READ_JSON_MAX_BYTES
        } else {
            ferryx_hub::sync::EXCHANGE_BODY_MAX
        };
        max_body + 64 * 1024
    };

    async fn paired_host_exchange(
        connection: &mut ActiveConnection,
        request: &DaemonRequest,
    ) -> crate::paired_host::service::Result<DaemonResponse> {
        use crate::paired_host::service::ServiceError;
        use tokio::io::AsyncReadExt;
        let mut bytes = serde_json::to_vec(request).map_err(|_| ServiceError::unavailable())?;
        if bytes.len() > Self::PAIRED_HOST_REQUEST_LIMIT {
            return Err(ServiceError::new(
                "PAYLOAD_TOO_LARGE",
                format!(
                    "paired host request ({} bytes) exceeds local daemon frame limit ({} bytes)",
                    bytes.len(),
                    Self::PAIRED_HOST_REQUEST_LIMIT
                ),
            ));
        }
        bytes.push(b'\n');
        connection
            .writer
            .write_all(&bytes)
            .await
            .map_err(|_| ServiceError::unavailable())?;
        connection
            .writer
            .flush()
            .await
            .map_err(|_| ServiceError::unavailable())?;
        let mut response = Vec::new();
        const LIMIT: usize = DaemonClient::PAIRED_HOST_RESPONSE_LIMIT;
        (&mut connection.reader)
            .take((LIMIT + 1) as u64)
            .read_until(b'\n', &mut response)
            .await
            .map_err(|_| ServiceError::unavailable())?;
        if response.len() > LIMIT || response.last() != Some(&b'\n') {
            return Err(ServiceError::unavailable());
        }
        serde_json::from_slice(&response).map_err(|_| ServiceError::unavailable())
    }
    pub const PAIRED_MUTATION_BUDGET_SECS: u64 = 60;
    pub const PAIRED_CAPABILITIES_BUDGET_SECS: u64 = 45;
    pub const PAIRED_JOURNAL_BUDGET_SECS: u64 = 45;
    pub const PAIRED_QUERY_BUDGET_SECS: u64 = 45;
    pub const PAIRED_TICKET_BUDGET_SECS: u64 = 45;
    pub const PAIRED_HANDSHAKE_MARGIN_SECS: u64 = 30;
    pub const PAIRED_MUTATION_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS
            + Self::PAIRED_JOURNAL_BUDGET_SECS
            + Self::PAIRED_MUTATION_BUDGET_SECS
            + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );
    pub const PAIRED_QUERY_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS
            + Self::PAIRED_JOURNAL_BUDGET_SECS
            + Self::PAIRED_QUERY_BUDGET_SECS
            + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );
    pub const PAIRED_REATTACH_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS
            + Self::PAIRED_QUERY_BUDGET_SECS
            + Self::PAIRED_TICKET_BUDGET_SECS
            + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );
    pub const PAIRED_REVOKE_OUTER_TIMEOUT: Duration = Duration::from_secs(
        Self::PAIRED_CAPABILITIES_BUDGET_SECS + Self::PAIRED_HANDSHAKE_MARGIN_SECS,
    );
    pub const PAIRED_DEFAULT_OUTER_TIMEOUT: Duration = Duration::from_secs(45);
    pub const REMOTE_CONTROL_OUTER_TIMEOUT: Duration = Duration::from_secs(
        crate::ssh::bridge::DEFAULT_RPC_TIMEOUT.as_secs() * 2
            + crate::terminal::remote::INPUT_QUEUE_TIMEOUT.as_secs()
            + 5,
    );

    pub fn outer_deadline_for_request(request: &DaemonRequest) -> Duration {
        match request {
            DaemonRequest::PairedHostOperation { request: op } => {
                if let crate::paired_host::client::Operation::AgentControl {
                    op: crate::agent_control::AgentControlOp::Wait { timeout_ms, .. },
                    ..
                } = &op.operation
                {
                    std::time::Duration::from_millis(
                        (*timeout_ms)
                            .min(crate::agent_control::policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                            .saturating_add(15_000),
                    )
                } else if op.operation.is_mutation() {
                    Self::PAIRED_MUTATION_OUTER_TIMEOUT
                } else {
                    Self::PAIRED_QUERY_OUTER_TIMEOUT
                }
            }
            DaemonRequest::AgentControl {
                request: crate::agent_control::AgentControlOp::Wait { timeout_ms, .. },
                ..
            } => std::time::Duration::from_millis(
                (*timeout_ms)
                    .min(crate::agent_control::policy::AGENT_CONTROL_TIMEOUT_MAX_MS)
                    .saturating_add(15_000),
            ),
            // A delivery waits for the pane to be ready, the target's submit, then its turn
            // start, on top of the paired host's own budget for all three.
            DaemonRequest::AgentControl {
                request: crate::agent_control::AgentControlOp::Deliver { observe_ms, .. },
                ..
            } => {
                crate::agent_control::delivery::PANE_READY_WAIT
                    + crate::agent_control::delivery::observe_deadline(*observe_ms)
                    + std::time::Duration::from_millis(
                        crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS,
                    )
                    + std::time::Duration::from_secs(25)
            }
            DaemonRequest::PairedTerminalReattach { .. } => Self::PAIRED_REATTACH_OUTER_TIMEOUT,
            // The daemon re-checks Capabilities before it revokes.
            DaemonRequest::PairedHostRevoke { .. } => Self::PAIRED_REVOKE_OUTER_TIMEOUT,
            DaemonRequest::RemoteWrite { .. } | DaemonRequest::RemoteResize { .. } => {
                Self::REMOTE_CONTROL_OUTER_TIMEOUT
            }
            _ => Self::PAIRED_DEFAULT_OUTER_TIMEOUT,
        }
    }

    /// Connect only: capability absence never triggers spawn, upgrade, or retry.
    async fn paired_host_request(
        &self,
        request: DaemonRequest,
    ) -> crate::paired_host::service::Result<DaemonResponse> {
        let timeout = Self::outer_deadline_for_request(&request);
        self.paired_host_request_with_timeout(request, timeout)
            .await
    }

    async fn paired_host_request_with_timeout(
        &self,
        request: DaemonRequest,
        timeout: Duration,
    ) -> crate::paired_host::service::Result<DaemonResponse> {
        use crate::paired_host::service::ServiceError;
        tokio::time::timeout(timeout, async {
            let mut connection = self.paired_host_connection().await?;
            match Self::paired_host_exchange(&mut connection, &request).await? {
                DaemonResponse::PairedHostError { error } => Err(error),
                response => Ok(response),
            }
        })
        .await
        .map_err(|_| ServiceError::new("TIMEOUT", "operation timed out"))?
    }

    /// Why a paired-host request reached no daemon. An existing-only client (`remote ssh-grant`)
    /// answers [`DAEMON_NOT_RUNNING`] when no daemon owns the endpoint, so `ssh-grant` can exit
    /// with the code the SSH router starts the target's daemon on; every other failure keeps
    /// `PAIRED_HOST_UNAVAILABLE`.
    async fn paired_host_unreachable(&self) -> crate::paired_host::service::ServiceError {
        use crate::paired_host::service::ServiceError;
        if self.existing_only.is_none() {
            return ServiceError::unavailable();
        }
        if self.existing_only_absence().await.message == EXISTING_ONLY_NO_DAEMON_MESSAGE {
            ServiceError::new(DAEMON_NOT_RUNNING, EXISTING_ONLY_NO_DAEMON_MESSAGE)
                .with_retryable(true)
        } else {
            ServiceError::unavailable()
        }
    }

    async fn paired_host_connection(
        &self,
    ) -> crate::paired_host::service::Result<ActiveConnection> {
        use crate::paired_host::service::ServiceError;
        let socket_path = self.socket_path.clone();
        let reachable =
            crate::ipc::run_blocking(move || Self::validate_existing_socket_path(&socket_path))
                .await
                .is_ok();
        let stream = if reachable {
            Self::connect_socket(&self.socket_path).await.ok()
        } else {
            None
        };
        let Some(stream) = stream else {
            return Err(self.paired_host_unreachable().await);
        };
        let credential = read_transport_token_for(&self.socket_path);
        let (reader, writer) = stream.into_split();
        let mut connection = ActiveConnection {
            reader: BufReader::new(reader),
            writer,
            capabilities: Vec::new(),
        };
        connection.capabilities = match Self::paired_host_exchange(
            &mut connection,
            &DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: credential,
            },
        )
        .await?
        {
            DaemonResponse::HandshakeOk {
                version: DAEMON_PROTOCOL_VERSION,
                capabilities,
                ..
            } => capabilities,
            _ => return Err(ServiceError::unavailable()),
        };
        if connection.needs_capability_fallback("pairedHostInventoryV1") {
            let capabilities =
                match Self::paired_host_exchange(&mut connection, &DaemonRequest::GetCapabilities)
                    .await?
                {
                    DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
                    _ => return Err(ServiceError::unavailable()),
                };
            connection.merge_capabilities(capabilities);
        }
        if !connection.has_capability("pairedHostInventoryV1") {
            return Err(ServiceError::unavailable());
        }
        Ok(connection)
    }

    async fn paired_host_optional_request(
        &self,
        required_capability: &str,
        request: DaemonRequest,
    ) -> crate::paired_host::service::Result<Option<DaemonResponse>> {
        use crate::paired_host::service::ServiceError;
        tokio::time::timeout(Self::outer_deadline_for_request(&request), async {
            let mut connection = self.paired_host_connection().await?;
            if connection.needs_capability_fallback(required_capability) {
                let capabilities = match Self::paired_host_exchange(
                    &mut connection,
                    &DaemonRequest::GetCapabilities,
                )
                .await?
                {
                    DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
                    _ => return Err(ServiceError::unavailable()),
                };
                connection.merge_capabilities(capabilities);
            }
            if !connection.has_capability(required_capability) {
                return Ok(None);
            }
            match Self::paired_host_exchange(&mut connection, &request).await? {
                DaemonResponse::PairedHostError { error } => Err(error),
                response => Ok(Some(response)),
            }
        })
        .await
        .map_err(|_| ServiceError::new("TIMEOUT", "operation timed out"))?
    }
    pub async fn paired_terminal_reattach(
        &self,
        descriptor: crate::terminal::paired_daemon::Descriptor,
    ) -> Result<(String, crate::scoped_contracts::Epoch), crate::paired_host::client::ClientError>
    {
        use crate::paired_host::client::ClientError;
        match self
            .paired_host_request(DaemonRequest::PairedTerminalReattach { descriptor })
            .await
            .map_err(|e| ClientError::local(&e.code))?
        {
            DaemonResponse::PairedTerminalReattachOk {
                session_id,
                generation,
            } => Ok((session_id, generation)),
            DaemonResponse::PairedHostOperationError { error } => Err(error),
            _ => Err(ClientError::local("PAIRED_PROXY_UNAVAILABLE")),
        }
    }

    pub async fn retry_paired_session(
        &self,
        backend_session_id: String,
        daemon_epoch: String,
        incarnation: String,
    ) -> Result<DaemonResponse, IpcError> {
        self.paired_host_request(DaemonRequest::RetryPairedSession {
            backend_session_id,
            daemon_epoch,
            incarnation,
        })
        .await
        .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.message))
    }
    pub async fn paired_load_history(
        &self,
        backend_session_id: String,
    ) -> Result<DaemonResponse, IpcError> {
        self.paired_host_request(DaemonRequest::PairedLoadHistory { backend_session_id })
            .await
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.message))
    }
    pub async fn paired_recovery_outcome(
        &self,
        backend_session_id: String,
    ) -> Result<DaemonResponse, IpcError> {
        self.paired_host_request(DaemonRequest::PairedRecoveryOutcome { backend_session_id })
            .await
            .map_err(|error| IpcError::new(IpcErrorCode::IoError, error.message))
    }
    pub async fn paired_terminal_detach(
        &self,
        session_id: String,
    ) -> crate::paired_host::service::Result<()> {
        match self
            .paired_host_request(DaemonRequest::PairedTerminalDetach { session_id })
            .await?
        {
            DaemonResponse::CloseOk => Ok(()),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_terminal_descriptor(
        &self,
        session_id: String,
    ) -> Result<
        Option<crate::terminal::paired_daemon::Descriptor>,
        crate::paired_host::client::ClientError,
    > {
        match self
            .paired_host_request(DaemonRequest::PairedTerminalDescriptor {
                session_id: session_id.clone(),
            })
            .await
            .map_err(|e| crate::paired_host::client::ClientError::local(&e.code))?
        {
            DaemonResponse::PairedTerminalDescriptorOk { descriptor } => Ok(descriptor),
            // P12 (round 2 & 3): daemon errors and unexpected response variants
            // are NOT "no descriptor" — propagate them so close_terminal cannot
            // silently skip the remote close on a lookup failure.
            DaemonResponse::Error {
                message: _, code, ..
            } => Err(crate::paired_host::client::ClientError {
                code: code.unwrap_or_else(|| "DESCRIPTOR_LOOKUP_FAILED".into()),
                machine_error: None,
                ambiguous: false,
                request_id: Some(session_id),
            }),
            _ => Err(crate::paired_host::client::ClientError {
                code: "UNEXPECTED_DAEMON_RESPONSE".into(),
                machine_error: None,
                ambiguous: false,
                request_id: Some(session_id),
            }),
        }
    }
    pub async fn remote_allocate_attach_session(
        &self,
    ) -> crate::paired_host::service::Result<crate::remote::attach_client::AttachSession> {
        match self
            .paired_host_request(DaemonRequest::RemoteAllocateAttachSession)
            .await?
        {
            DaemonResponse::RemoteAttachSessionOk {
                session_id,
                machine_id,
                machine_attach_public_key,
                enrollment_epoch,
                relay_origin,
            } => Ok(crate::remote::attach_client::AttachSession {
                session_id,
                machine_id,
                machine_attach_public_key,
                enrollment_epoch,
                relay_origin,
            }),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }

    pub async fn paired_host_list(
        &self,
    ) -> crate::paired_host::service::Result<Vec<crate::paired_host::inventory::HostView>> {
        match self
            .paired_host_request(DaemonRequest::PairedHostList)
            .await?
        {
            DaemonResponse::PairedHostListOk { hosts } => Ok(hosts),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// `Ok(None)` when the running daemon predates `pairedHostReachabilityV1`: the request
    /// is then never sent, so an old daemon never sees an unknown request type.
    pub async fn paired_host_reachability_list(
        &self,
    ) -> crate::paired_host::service::Result<
        Option<Vec<crate::paired_host::reachability::HostReachability>>,
    > {
        match self
            .paired_host_optional_request(
                crate::paired_host::reachability::PAIRED_HOST_REACHABILITY_CAPABILITY,
                DaemonRequest::PairedHostReachabilityList,
            )
            .await?
        {
            Some(DaemonResponse::PairedHostReachabilityListOk { entries }) => Ok(Some(entries)),
            None => Ok(None),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// Never sends the new request to a daemon that predates this capability.
    pub async fn paired_host_platform_list(
        &self,
    ) -> crate::paired_host::service::Result<
        Option<Vec<crate::paired_host::platform_view::HostPlatformView>>,
    > {
        match self
            .paired_host_optional_request(
                crate::paired_host::platform_view::PAIRED_HOST_PLATFORM_CAPABILITY,
                DaemonRequest::PairedHostPlatformList,
            )
            .await?
        {
            Some(DaemonResponse::PairedHostPlatformListOk { entries }) => Ok(Some(entries)),
            None => Ok(None),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }

    /// `Ok(None)` when the running daemon predates `pairedHostRouteV1`: the request is then
    /// never sent, so an old daemon never sees an unknown request type.
    pub async fn paired_host_route_list(
        &self,
    ) -> crate::paired_host::service::Result<Option<Vec<crate::paired_host::route_view::HostRoute>>>
    {
        match self
            .paired_host_optional_request(
                crate::paired_host::route_view::PAIRED_HOST_ROUTE_CAPABILITY,
                DaemonRequest::PairedHostRouteList,
            )
            .await?
        {
            Some(DaemonResponse::PairedHostRouteListOk { entries }) => Ok(Some(entries)),
            None => Ok(None),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_operation(
        &self,
        request: crate::paired_host::client::OperationRequest,
    ) -> Result<
        crate::paired_host::client::OperationResponse,
        crate::paired_host::client::ClientError,
    > {
        use crate::paired_host::client::{ClientError, Operation};
        let request_id = match &request.operation {
            Operation::RegisterProject { request } => Some(request.request_id.clone()),
            Operation::UnregisterProject { request, .. } => Some(request.request_id.clone()),
            Operation::CreateWorktree { request } => Some(request.request_id.clone()),
            Operation::DeleteWorktree { request } => Some(request.request_id.clone()),
            Operation::CreateSession { request } => Some(request.request_id.clone()),
            Operation::CloseSession { request, .. } => Some(request.request_id.clone()),
            Operation::PasteUploadChunk { request } => Some(request.request_id.clone()),
            Operation::Capabilities
            | Operation::Directories { .. }
            | Operation::DiscoverRepos { .. }
            | Operation::Projects
            | Operation::Worktrees { .. }
            | Operation::WorktreeStatus { .. }
            | Operation::Sessions { .. }
            | Operation::Session { .. }
            | Operation::DagStream { .. }
            | Operation::SocketForward
            | Operation::Exec
            | Operation::TcpForward
            | Operation::Ssh
            | Operation::FileRead { .. }
            | Operation::FileWrite { .. }
            | Operation::FileList { .. }
            | Operation::FileMkdir { .. }
            | Operation::LayoutGet { .. }
            // A layout write carries no journal id: its base revision makes a replay a no-op.
            | Operation::LayoutPut { .. }
            | Operation::Resources
            | Operation::ResourceProcesses { .. }
            | Operation::KillProcess { .. }
            | Operation::Operation { .. } => None,
            // A browser command carries no journal id: the host's driver lease, not a replay
            // token, is what keeps a repeated command from applying twice.
            Operation::Browser { .. }
            | Operation::BrowserSessions
            | Operation::BrowserOpen { .. }
            | Operation::BrowserClose { .. } => None,
            // Idempotent: a holder's fence push raises a maximum and never types anything.
            Operation::SupervisorFence { .. } => None,
            Operation::AgentControl { op, .. } => op.mutation_request_id(),
            Operation::SupervisorRequest { envelope } => envelope
                .get("requestId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            // A converse names its own request id; a lost answer may have stored the message.
            Operation::SupervisorConverse { input, .. } => input
                .get("requestId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            // A chat send names its request id; the holder runs one id at most once.
            Operation::SupervisorPeerChat { op, .. } => op
                .get("input")
                .and_then(|input| input.get("requestId"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            Operation::SupervisorObserve { .. }
            | Operation::LaneLifecycle { .. }
            | Operation::SupervisorRead { .. }
            | Operation::SupervisorControl { .. }
            // An exchange round is idempotent: a merged row is skipped the second time.
            | Operation::SupervisorPeerMemorySync { .. }
            // A lease request is never replayed: a lost reply is a refused lease, and the remote
            // asks again with a fresh request. A revocation page is a read.
            | Operation::VaultLeaseRequest { .. }
            | Operation::VaultRevocationPage { .. } => None,
        };
        let transport_error = |error: crate::paired_host::service::ServiceError| ClientError {
            // A local payload-size rejection happens before writing to the daemon socket, so the
            // remote mutation definitively did not run and must not be marked ambiguous/retryable.
            ambiguous: request_id.is_some() && error.code != "PAYLOAD_TOO_LARGE",
            code: error.code,
            machine_error: None,
            request_id: request_id.clone(),
        };
        // IPC cannot establish whether the remote mutation committed. In particular,
        // its retained 35s deadline can expire during the inner 40s HTTP attempt.
        // Preserve reconciliation identity without retrying or changing daemon errors.
        let host_id = request.host_id.clone();
        let generation = request.generation;
        let result = match self
            .paired_host_request(DaemonRequest::PairedHostOperation { request })
            .await
            .map_err(transport_error)?
        {
            DaemonResponse::PairedHostOperationOk { response } => Ok(response),
            DaemonResponse::PairedHostOperationError { error } => Err(error),
            _ => Err(transport_error(
                crate::paired_host::service::ServiceError::unavailable(),
            )),
        };
        match result {
            Ok(response) => Ok(response),
            Err(error) => {
                // R5-N4: a definitive UNAUTHORIZED must fence the native inventory
                // to a revoked state; otherwise a later same-generation cached
                // event or list resurrects paired UI state without reauthentication.
                // The daemon revokes only when its own Capabilities re-check confirms
                // the rejection (`MachineClient::confirm_and_revoke`). An expired token is the
                // same auth failure: the probe loop already revokes on it.
                if error.code == "UNAUTHORIZED" || error.code == "TOKEN_EXPIRED" {
                    let _ = self
                        .paired_host_request(DaemonRequest::PairedHostRevoke {
                            host_id,
                            generation,
                        })
                        .await;
                }
                Err(error)
            }
        }
    }
    pub async fn paired_host_capabilities(
        &self,
    ) -> crate::paired_host::service::Result<serde_json::Value> {
        // The connect-only path checks inventory support before forwarding this query.
        match self
            .paired_host_request(DaemonRequest::GetCapabilities)
            .await?
        {
            DaemonResponse::CapabilitiesOk { capabilities } => Ok(serde_json::json!({
                "pairedHostInventoryV1": true,
                "pairedDaemonProxyV1": true,
                "pairedHostE2EV1": capabilities.iter().any(|c| c == "pairedHostE2EV1"),
            })),
            _ => Ok(serde_json::json!({
                "pairedHostInventoryV1": true,
                "pairedDaemonProxyV1": true,
                "pairedHostE2EV1": false,
            })),
        }
    }
    /// The local daemon's advertised capability list, over the connect-only paired path.
    pub async fn paired_daemon_capabilities(
        &self,
    ) -> crate::paired_host::service::Result<Vec<String>> {
        match self
            .paired_host_request(DaemonRequest::GetCapabilities)
            .await?
        {
            DaemonResponse::CapabilitiesOk { capabilities } => Ok(capabilities),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_read(
        &self,
        request: crate::paired_host::inventory::MigrationReceipt,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        match self
            .paired_host_request(DaemonRequest::PairedHostRead { request })
            .await?
        {
            DaemonResponse::PairedHostReadOk { host } => Ok(host),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// The paired row for the Ferryx daemon an SSH host runs, pairing it over SSH when needed.
    pub async fn paired_host_ssh_route(
        &self,
        host: crate::ssh::SshHost,
    ) -> Result<crate::paired_host::inventory::HostView, IpcError> {
        match self
            .send_request(DaemonRequest::PairedHostSshRoute { host })
            .await?
        {
            DaemonResponse::PairedHostReadOk { host } => Ok(host),
            DaemonResponse::WorktreeError { error } => Err(error),
            _ => Err(IpcError::internal(
                "Daemon does not support SSH daemon routing",
            )),
        }
    }
    /// The phase of a Ferryx install the daemon is running on SSH host `host_id`, if any.
    pub async fn ssh_install_progress(&self, host_id: String) -> Result<Option<String>, IpcError> {
        match self
            .send_request(DaemonRequest::SshInstallProgress { host_id })
            .await?
        {
            DaemonResponse::SshInstallProgressOk { phase } => Ok(phase),
            DaemonResponse::WorktreeError { error } => Err(error),
            _ => Err(IpcError::internal(
                "Daemon does not report SSH install progress",
            )),
        }
    }
    pub async fn paired_host_pair(
        &self,
        request: crate::paired_host::service::PairRequest,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        match self
            .paired_host_request(DaemonRequest::PairedHostPair { request })
            .await?
        {
            DaemonResponse::PairedHostPairOk { host } => Ok(host),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_migrate_legacy(
        &self,
        request: crate::paired_host::service::MigrationRequest,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::MigrationReceipt> {
        match self
            .paired_host_request(DaemonRequest::PairedHostMigrateLegacy { request })
            .await?
        {
            DaemonResponse::PairedHostMigrateLegacyOk { receipt } => Ok(receipt),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_forget(
        &self,
        host_id: String,
        expected_generation: crate::scoped_contracts::Epoch,
    ) -> crate::paired_host::service::Result<()> {
        match self
            .paired_host_request(DaemonRequest::PairedHostForget {
                host_id,
                expected_generation,
            })
            .await?
        {
            DaemonResponse::PairedHostForgetOk => Ok(()),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_reconcile(
        &self,
    ) -> crate::paired_host::service::Result<crate::paired_host::account_reconcile::ReconcileReport>
    {
        match self
            .paired_host_request(DaemonRequest::PairedHostReconcile)
            .await?
        {
            DaemonResponse::PairedHostReconcileOk { report } => Ok(report),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// Hands the account session to the daemon: signing in pairs every machine of the account.
    /// `session_token: None` is sign-out.
    pub async fn paired_host_adopt_account_session(
        &self,
        account_origin: String,
        session_token: Option<String>,
    ) -> crate::paired_host::service::Result<crate::paired_host::account_reconcile::ReconcileReport>
    {
        match self
            .paired_host_request(DaemonRequest::PairedHostAdoptAccountSession {
                account_origin,
                session_token,
            })
            .await?
        {
            DaemonResponse::PairedHostReconcileOk { report } => Ok(report),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_redeem_grant(
        &self,
        request: crate::paired_host::service::RedeemGrantRequest,
    ) -> crate::paired_host::service::Result<crate::paired_host::inventory::HostView> {
        match self
            .paired_host_request(DaemonRequest::PairedHostRedeemGrant { request })
            .await?
        {
            DaemonResponse::PairedHostPairOk { host } => Ok(host),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    /// The machine grant for the SSH login running this process (`ferryx-cli remote ssh-grant`).
    /// The connection goes through the uid-checked owner socket path, so a daemon socket owned
    /// by another user is refused before anything is sent.
    pub async fn remote_issue_ssh_grant(
        &self,
        attach_public_key: String,
    ) -> crate::paired_host::service::Result<crate::remote::auth::SshLoginGrant> {
        match self
            .paired_host_request(DaemonRequest::RemoteIssueSshGrant { attach_public_key })
            .await?
        {
            DaemonResponse::RemoteSshGrantOk { grant } => Ok(grant),
            DaemonResponse::Error {
                code: Some(code),
                message,
                ..
            } => Err(crate::paired_host::service::ServiceError::new(
                code, message,
            )),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }
    pub async fn paired_host_client_attach_public_key(
        &self,
    ) -> crate::paired_host::service::Result<String> {
        match self
            .paired_host_request(DaemonRequest::PairedHostClientAttachKey)
            .await?
        {
            DaemonResponse::PairedHostClientAttachKeyOk { public_key } => Ok(public_key),
            _ => Err(crate::paired_host::service::ServiceError::unavailable()),
        }
    }

    /// Asks the running daemon to hand over to this build's staged runtime generation through the
    /// control channel (todo 8). A pre-plan daemon (no control endpoint) is left alone and
    /// answers UpgradeUnsupported; the protocol-5 UpgradeBinary request is never sent.
    pub async fn upgrade_binary(&self) -> Result<DaemonResponse, IpcError> {
        let outcome = request_upgrade_via_control(&self.control_runtime_dir(), stage_own_runtime)
            .await
            .map_err(IpcError::internal)?;
        Ok(match outcome {
            ControlUpgradeOutcome::Accepted { .. } => DaemonResponse::UpgradeScheduled,
            ControlUpgradeOutcome::LegacyDaemonLeftAlone
            | ControlUpgradeOutcome::Unsupported
            | ControlUpgradeOutcome::Refused(_) => DaemonResponse::UpgradeUnsupported,
        })
    }

    /// The runtime dir holding this client's data endpoint, where the owner's control endpoint
    /// lives (control-channel upgrade and the update-pending state).
    fn control_runtime_dir(&self) -> PathBuf {
        self.socket_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::daemon::server::get_runtime_dir)
    }

    pub fn epoch(&self) -> Option<u64> {
        *self.epoch.read()
    }

    fn validate_existing_socket_path(path: &Path) -> Result<(), IpcError> {
        #[cfg(feature = "local-split-qa")]
        {
            if let Some(forwarder) = Self::resolve_qa_forwarder_socket_path() {
                if path == forwarder {
                    return Ok(());
                }
            }
        }
        // `new_with_socket` is a dependency-injection hook used by tests and local harnesses
        // with arbitrary temporary UDS paths. Section-9 trust requirements govern the fixed
        // production runtime endpoint, so do not impose `/tmp/ferryx-{uid}` directory-mode
        // semantics on unrelated injected sockets.
        if path != get_socket_path() {
            return Ok(());
        }
        validate_runtime_socket_path(path).map_err(daemon_socket_trust_error)
    }

    #[cfg(all(test, unix))]
    fn validate_existing_socket_path_for_uid(
        path: &Path,
        expected_uid: libc::uid_t,
    ) -> Result<(), IpcError> {
        crate::daemon::server::validate_runtime_socket_path_for_uid(path, expected_uid)
            .map_err(daemon_socket_trust_error)
    }

    #[cfg(unix)]
    async fn connect_socket(path: &Path) -> Result<DaemonStream, std::io::Error> {
        DaemonStream::connect(path).await
    }

    #[cfg(not(unix))]
    async fn connect_socket(path: &Path) -> Result<DaemonStream, std::io::Error> {
        let port_str = fs::read_to_string(path)?;
        let port: u16 = port_str
            .trim()
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        DaemonStream::connect(format!("127.0.0.1:{port}")).await
    }

    #[cfg(feature = "local-split-qa")]
    pub fn resolve_qa_forwarder_socket_path_from(
        forwarder_override: Option<&Path>,
        data_dir: Option<&Path>,
        runtime_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        let path = forwarder_override?;
        let data_path = data_dir?;
        let _runtime_path = runtime_dir?;

        let parent = path.parent()?;
        let Ok(canonical_parent) = parent.canonicalize() else {
            return None;
        };
        let Ok(canonical_data) = data_path.canonicalize() else {
            return None;
        };

        let Some(profile_dir) = canonical_data.parent() else {
            return None;
        };
        if profile_dir == Path::new("/") || !canonical_parent.starts_with(profile_dir) {
            return None;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(meta) = fs::metadata(&canonical_parent) else {
                return None;
            };
            let current_uid = unsafe { libc::getuid() };
            if meta.uid() != current_uid {
                return None;
            }
            if let Ok(symlink_meta) = fs::symlink_metadata(&path) {
                if symlink_meta.file_type().is_symlink() || symlink_meta.uid() != current_uid {
                    return None;
                }
            }
        }

        #[cfg(not(unix))]
        {
            if !canonical_parent.exists() {
                return None;
            }
        }

        Some(path.to_path_buf())
    }

    #[cfg(feature = "local-split-qa")]
    pub fn resolve_qa_forwarder_socket_path() -> Option<PathBuf> {
        let forwarder_raw = std::env::var_os("FERRYX_FORWARDER_SOCKET")?;
        if forwarder_raw.is_empty() {
            return None;
        }
        let data_raw = std::env::var_os("FERRYX_DATA_DIR")?;
        let runtime_raw = std::env::var_os("FERRYX_RUNTIME_DIR")?;

        Self::resolve_qa_forwarder_socket_path_from(
            Some(Path::new(&forwarder_raw)),
            Some(Path::new(&data_raw)),
            Some(Path::new(&runtime_raw)),
        )
    }

    pub(crate) fn resolve_default_socket_path() -> PathBuf {
        #[cfg(feature = "local-split-qa")]
        {
            if let Some(forwarder) = Self::resolve_qa_forwarder_socket_path() {
                return forwarder;
            }
        }
        get_socket_path()
    }

    fn upgrade_rpc_client(&self) -> Self {
        Self {
            socket_path: self.socket_path.clone(),
            connection: Arc::new(Mutex::new(None)),
            interactive_connection: Arc::new(Mutex::new(None)),
            spawn_connections: Arc::new(SpawnConnectionPool::new()),
            remote_connections: Arc::clone(&self.remote_connections),
            local_connections: Arc::clone(&self.local_connections),
            epoch: Arc::new(parking_lot::RwLock::new(None)),
            capability_cache: Arc::new(parking_lot::RwLock::new(None)),
            upgrade_requested: Arc::clone(&self.upgrade_requested),
            upgrade_retry_after: Arc::clone(&self.upgrade_retry_after),
            local_control_verified: Arc::clone(&self.local_control_verified),
            spawn_lock: Arc::new(Mutex::new(())),
            existing_only: self.existing_only,
        }
    }

    fn maybe_trigger_upgrade_if_stale(
        &self,
        daemon_version: Option<String>,
        daemon_mtime_ms: Option<u64>,
    ) {
        if cfg!(debug_assertions) {
            return;
        }
        let own_version = env!("CARGO_PKG_VERSION");
        let own_exe = std::env::current_exe().ok();
        let own_mtime = own_exe
            .as_ref()
            .and_then(|exe| crate::daemon::server::get_file_mtime_ms(exe));

        if !should_request_upgrade(
            daemon_version.as_deref(),
            own_version,
            daemon_mtime_ms,
            own_mtime,
        ) {
            return;
        }

        if !self.admit_upgrade_attempt() {
            return;
        }

        let temp_client = self.upgrade_rpc_client();
        let target_client = self.clone();
        let control_dir = self.control_runtime_dir();

        tokio::spawn(Self::run_upgrade_attempt(
            temp_client,
            target_client,
            control_dir,
            StaleDaemon {
                version: daemon_version,
                mtime_ms: daemon_mtime_ms,
                own_mtime,
            },
            stage_own_runtime,
            UpgradeRetryPolicy::PRODUCTION,
        ));
    }

    /// Takes the once-per-run upgrade latch.
    fn admit_upgrade_attempt(&self) -> bool {
        if self
            .upgrade_retry_after
            .lock()
            .is_some_and(|after| std::time::Instant::now() < after)
        {
            return false;
        }
        self.upgrade_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The attempt ended without a definitive answer (the daemon could not be asked): a later
    /// handshake may try again once the cooldown has passed.
    fn release_upgrade_latch_after_transient_failure(&self) {
        *self.upgrade_retry_after.lock() = Some(std::time::Instant::now() + UPGRADE_RETRY_COOLDOWN);
        self.upgrade_requested.store(false, Ordering::SeqCst);
    }

    /// One upgrade attempt against the running daemon, after the latch was taken.
    async fn run_upgrade_attempt<F, Fut>(
        temp_client: DaemonClient,
        target_client: DaemonClient,
        control_dir: PathBuf,
        stale: StaleDaemon,
        stage: F,
        policy: UpgradeRetryPolicy,
    ) where
        F: Fn() -> Fut,
        Fut: std::future::Future<
            Output = Result<crate::daemon::runtime_stage::StagedRuntime, String>,
        >,
    {
        let StaleDaemon {
            version: daemon_version,
            mtime_ms: daemon_mtime_ms,
            own_mtime,
        } = stale;
        let own_version = env!("CARGO_PKG_VERSION");
        // Handing a busy daemon of a lossy version over to this binary would kill the
        // terminals it serves, so that daemon keeps running until it is idle. The flag stays
        // set for that definitive answer, so this GUI checks once per run instead of on every
        // reconnect; a transient failure releases it after a cooldown.
        // A keeper is what makes an exported session outlive the daemon that serves it. Without a
        // live keeper the sessions this daemon holds die with it, so a handover with live sessions
        // is unsafe no matter which version is running.
        // A retry after a busy commit runs this whole check again: the daemon's sessions may
        // have changed during the delay.
        let mut busy_retries = 0;
        loop {
            // Probe control-v1 once and reuse the same connection for `RequestUpgrade`.
            // A single-daemon host advertising `RequestUpgrade` + `handover-v1` preserves live
            // PTYs directly via rolling `SCM_RIGHTS` handover without a separate PTY keeper.
            let control_outcome: Result<ControlUpgradeOutcome, String> = {
                use crate::daemon::control::{
                    self, ControlConnection, ControlReply, ControlRequest,
                };
                match control::connect(&control_dir).await {
                    Ok(ControlConnection::Connected(mut control_client)) => {
                        match control_client.call(&ControlRequest::Hello).await {
                            Ok(ControlReply::Hello(hello)) => match upgrade_route(Some(&hello)) {
                                UpgradeRoute::RequestUpgrade => {
                                    tracing::info!(
                                        "Daemon binary is stale (running daemon version: {daemon_version:?}, mtime: {daemon_mtime_ms:?}; own GUI version: {own_version}, mtime: {own_mtime:?}). Requesting a single-daemon handover upgrade through the control channel."
                                    );
                                    send_request_upgrade_on_client(&mut control_client, &stage)
                                        .await
                                }
                                UpgradeRoute::LegacyDaemon => {
                                    Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone)
                                }
                                UpgradeRoute::Unsupported => Ok(ControlUpgradeOutcome::Unsupported),
                            },
                            Ok(other) => Err(format!("unexpected control Hello reply: {other:?}")),
                            Err(error) => Err(format!("control Hello failed: {error}")),
                        }
                    }
                    Ok(ControlConnection::Missing) => {
                        let keeper_live = {
                            use crate::daemon::crash_supervisor::KeeperPresence as _;
                            crate::daemon::crash_supervisor::KeeperSocketProbe::for_runtime()
                                .live_keeper()
                                .is_live()
                        };
                        match temp_client.list_sessions().await {
                            Ok(sessions)
                                if handover_would_lose_sessions(
                                    daemon_version.as_deref(),
                                    sessions.len(),
                                    keeper_live,
                                ) =>
                            {
                                tracing::warn!(
                                    daemon_version = ?daemon_version,
                                    live_sessions = sessions.len(),
                                    keeper_live,
                                    "Deferring the daemon upgrade: replacing this legacy daemon would lose the sessions it serves"
                                );
                                return;
                            }
                            Ok(_) => Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone),
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "Deferring the daemon upgrade: could not count the daemon's live sessions"
                                );
                                target_client.release_upgrade_latch_after_transient_failure();
                                return;
                            }
                        }
                    }
                    Err(error) => Err(format!("control connect failed: {error}")),
                }
            };
            match control_outcome {
                Ok(ControlUpgradeOutcome::Accepted {
                    generation_key,
                    requested_at_unix_ms,
                }) => {
                    tracing::info!(
                        "Daemon upgrade accepted: successor generation started as handover candidate. Invalidating cached connection."
                    );
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    target_client.invalidate_cached_connections().await;
                    // Accepted only means the candidate started; the commit is decided between it
                    // and the running daemon. A commit refused HANDOVER_BUSY leaves that daemon
                    // serving everything, so this GUI asks again later instead of staying on it
                    // for the rest of the run.
                    let result = await_handover_result(
                        &control_dir,
                        &generation_key,
                        requested_at_unix_ms,
                        policy.result_window,
                    )
                    .await;
                    if let Some(delay) =
                        handover_retry_delay(&result, busy_retries, policy.busy_retry_delays)
                    {
                        busy_retries += 1;
                        tracing::warn!(
                            ?result,
                            retry = busy_retries,
                            delay_ms = delay.as_millis() as u64,
                            "Daemon upgrade commit was refused busy; asking again after a delay"
                        );
                        tokio::time::sleep(delay).await;
                        // A late commit or another GUI may have completed this handover during
                        // the delay; asking again would only hand over to the same generation.
                        if control_reports_generation(&control_dir, &generation_key).await {
                            tracing::info!(
                                busy_retries,
                                "Requested daemon generation took over; no retry needed"
                            );
                            return;
                        }
                        continue;
                    }
                    tracing::info!(?result, busy_retries, "Daemon upgrade attempt settled");
                }
                Ok(ControlUpgradeOutcome::LegacyDaemonLeftAlone) => {
                    tracing::info!(
                        "Running daemon predates the control channel; it is left running and is replaced only after it exits on its own."
                    );
                }
                Ok(ControlUpgradeOutcome::Unsupported) => {
                    tracing::info!(
                        "Running daemon offers no handover upgrade on this platform. Suppressing further upgrade requests."
                    );
                }
                Ok(ControlUpgradeOutcome::Refused(code)) => {
                    tracing::info!(%code, "Daemon refused the upgrade request; it keeps serving every session.");
                    // UPGRADE_REFUSED means "not now" (an in-flight spawn holds the gate, a handover is
                    // already prepared, the successor job is busy): ask again after the cooldown.
                    if code == crate::daemon::control::CODE_UPGRADE_REFUSED {
                        target_client.release_upgrade_latch_after_transient_failure();
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to send daemon upgrade request: {e}");
                    target_client.release_upgrade_latch_after_transient_failure();
                }
            }
            return;
        }
    }

    /// Why an existing-only client reached no endpoint. Only an absent socket or one nothing
    /// listens on (connection refused) means no daemon; a socket that fails the trust check or
    /// refuses access belongs to an owner this client cannot reach.
    async fn existing_only_absence(&self) -> IpcError {
        let no_daemon = match fs::symlink_metadata(&self.socket_path) {
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            Ok(_) if Self::validate_existing_socket_path(&self.socket_path).is_err() => false,
            Ok(_) => matches!(
                Self::connect_socket(&self.socket_path).await,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused
            ),
        };
        let message = if no_daemon {
            EXISTING_ONLY_NO_DAEMON_MESSAGE
        } else {
            EXISTING_ONLY_UNREACHABLE_MESSAGE
        };
        IpcError::new(IpcErrorCode::HostUnavailable, message)
    }

    async fn try_connect_existing_socket(&self) -> Result<DaemonStream, std::io::Error> {
        if fs::symlink_metadata(&self.socket_path).is_ok()
            && Self::validate_existing_socket_path(&self.socket_path).is_ok()
        {
            Self::connect_socket(&self.socket_path).await
        } else {
            // A daemon from before the rename serves only /tmp/rorca-{uid}: reach it there
            // instead of reporting it busy, until it is upgraded.
            #[cfg(unix)]
            if self.socket_path == get_socket_path() {
                if let Some(legacy) = crate::daemon::server::legacy_owner_socket_path() {
                    if crate::daemon::server::validate_runtime_socket_path(&legacy).is_ok() {
                        return Self::connect_socket(&legacy).await;
                    }
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "daemon socket not found or invalid",
            ))
        }
    }

    async fn connect_or_spawn(&self) -> Result<DaemonStream, IpcError> {
        // Fast path: if daemon is already running, connect immediately without sleep or spawn lock.
        if let Ok(stream) = self.try_connect_existing_socket().await {
            return Ok(stream);
        }
        if let Some(wait) = self.existing_only {
            return match self.wait_for_supervised_daemon(wait).await {
                Ok(stream) => Ok(stream),
                Err(_) => Err(self.existing_only_absence().await),
            };
        }

        // Bounded retry loop only if the socket file already exists on disk (e.g. during rolling handover when old
        // daemon unlinks the socket and new daemon binds it). If no socket file exists, do not waste 200ms sleeping.
        if fs::symlink_metadata(&self.socket_path).is_ok() {
            for attempt in 0..5 {
                if let Ok(stream) = self.try_connect_existing_socket().await {
                    return Ok(stream);
                }
                if attempt < 4 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }

        // Single-flight spawn lock: ensures only one task attempts to spawn the daemon process at a time.
        let _spawn_guard = self.spawn_lock.lock().await;

        // Re-check after acquiring the lock: a concurrent task may have just finished spawning the daemon.
        if let Ok(stream) = self.try_connect_existing_socket().await {
            return Ok(stream);
        }

        // Owner admission (cross-process): classify the owner under admission.lock and start only
        // when it is Absent. An alive or unidentifiable owner is never reloaded or replaced; the
        // caller waits for its endpoint and otherwise reports DAEMON_BUSY.
        let paths = owner_admission::AdmissionPaths::for_endpoint(&self.socket_path);
        let admitted = {
            let paths = paths.clone();
            crate::ipc::run_blocking(move || {
                owner_admission::admit(
                    &paths,
                    &owner_admission::RuntimeProbe { paths: &paths },
                    &owner_admission::current_generation_key(),
                    owner_admission::ADMISSION_LOCK_DEADLINE,
                )
                .map_err(admission_error)
            })
            .await?
        };
        let _admission_guard = match admitted {
            owner_admission::Admit::Start(guard) => guard,
            owner_admission::Admit::Refuse(state) => {
                tracing::info!(
                    ?state,
                    "A daemon owner exists; waiting for its endpoint instead of starting one"
                );
                return self.wait_for_owner_endpoint(&state).await;
            }
        };

        // Launch external ferryx --daemon binary with exact bounded readiness event
        let binary_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ferryx"));

        // Prefer the supervised agent. It owns the daemon's lifetime, so quitting the GUI can no
        // longer take every terminal with it - the 2026-10-07 failure, where the daemon was a child
        // of the app and died with it leaving no record. The detached spawn below stays as the
        // fallback for platforms with no agent and for isolated runtimes, where installing one would
        // point the user's login autostart at a test build.
        // A user who turned autostart off still gets the start through the OS job (never as a GUI
        // child); the opt-out only keeps the job from launching at login. Nothing here ever
        // reloads a job: the owner was Absent under admission.
        // QA builds: FERRYX_QA_FORCE_FALLBACK=1 forces the detached fallback (todo 12 Q06).
        #[cfg(feature = "local-split-qa")]
        let supervised = crate::daemon::supervisor::supported()
            && !owner_admission::qa_probe_fault::force_fallback();
        #[cfg(not(feature = "local-split-qa"))]
        let supervised = crate::daemon::supervisor::supported();
        if supervised {
            let agent = crate::ipc::run_blocking(|| {
                crate::daemon::supervisor::ensure()
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))
            })
            .await;
            match agent {
                Ok(true) => {
                    tracing::info!("Daemon lifetime handed to the supervisor");
                    // A start was issued: wait for it, and never start a second daemon on top of
                    // a slow one. starting.json stays so other launchers see the pending start.
                    return self
                        .wait_for_supervised_daemon(DAEMON_READY_TIMEOUT)
                        .await
                        .map_err(|error| {
                            IpcError::new(
                                IpcErrorCode::DaemonBusy,
                                format!(
                                    "The supervised daemon did not publish its endpoint: {}",
                                    error.message
                                ),
                            )
                        });
                }
                // The job was already loaded and unchanged, so nothing was started (launchd ran it
                // once and the process is gone). Fall through to the detached spawn below instead
                // of reloading the job.
                Ok(false) => tracing::warn!(
                    "The supervisor started nothing; spawning a detached daemon instead"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    "Could not hand the daemon lifetime to the supervisor; spawning a detached daemon instead"
                ),
            }
            // No start was issued, so this caller's pending-start marker is withdrawn and the
            // owner is classified again, immediately before the fallback spawn.
            let paths = paths.clone();
            let state = crate::ipc::run_blocking(move || {
                owner_admission::withdraw_pending_start(&paths)
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))?;
                let state = owner_admission::classify_owner(&owner_admission::RuntimeProbe {
                    paths: &paths,
                });
                if state == owner_admission::OwnerState::Absent {
                    owner_admission::record_pending_start(
                        &paths,
                        &owner_admission::current_generation_key(),
                        owner_admission::unix_now_ms(),
                    )
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))?;
                }
                Ok(state)
            })
            .await?;
            if state != owner_admission::OwnerState::Absent {
                return self.wait_for_owner_endpoint(&state).await;
            }
        }

        // A detached daemon must outlive the GUI. Inside a job that forbids breakaway it would
        // stay in the GUI's job and die with it, so refuse instead of spawning it.
        #[cfg(windows)]
        if crate::util::detach_keeps_child_in_job(crate::util::windows_detach_flags()) {
            let paths = paths.clone();
            crate::ipc::run_blocking(move || {
                owner_admission::withdraw_pending_start(&paths)
                    .map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))
            })
            .await?;
            tracing::warn!(
                code = "DAEMON_DETACH_UNAVAILABLE",
                "Detach guard: the launcher's job forbids breakaway; no daemon was started"
            );
            return Err(IpcError::new(
                IpcErrorCode::DaemonDetachUnavailable,
                "Ferryx runs inside a job object that forbids breakaway; a daemon started from \
                 here would end with the app, so none was started",
            ));
        }

        let mut command = tokio::process::Command::new(&binary_path);
        command
            .arg("--daemon")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // The detach must be configured on the std command: a child cannot change its session after
        // `exec`, so `pre_exec` is the only place this can happen.
        crate::util::detach_launched_child(command.as_std_mut());
        let mut child = command.spawn().map_err(|e| {
            IpcError::new(
                IpcErrorCode::InternalError,
                format!(
                    "Failed to spawn Ferryx daemon process ({}): {e}",
                    binary_path.display()
                ),
            )
        })?;
        // The readiness-timeout kills below may only ever target this just-spawned child.
        let spawned_pid = child.id();

        let stdout = child.stdout.take().ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::InternalError,
                "Failed to capture daemon process stdout",
            )
        })?;

        if let Err(error) =
            wait_for_daemon_ready(BufReader::new(stdout), DAEMON_READY_TIMEOUT).await
        {
            debug_assert_eq!(
                child.id(),
                spawned_pid,
                "kill must target the spawned child"
            );
            let _ = child.kill().await;
            return Err(error);
        }

        if let Err(error) = Self::validate_existing_socket_path(&self.socket_path) {
            debug_assert_eq!(
                child.id(),
                spawned_pid,
                "kill must target the spawned child"
            );
            let _ = child.kill().await;
            return Err(error);
        }

        // Exactly one connection attempt after the readiness event; never poll and never fall back.
        Self::connect_socket(&self.socket_path).await.map_err(|e| {
            IpcError::new(
                IpcErrorCode::InternalError,
                format!("Failed to connect to daemon socket after readiness signal: {e}"),
            )
        })
    }

    /// Waits for a supervised daemon to publish its endpoint, then connects exactly once.
    ///
    /// A supervised daemon has no readiness pipe to read: the agent owns the process, so the socket
    /// becoming connectable is the only observable signal. The wait is bounded, so a refused or
    /// crashed agent reports an error instead of hanging the GUI.
    async fn wait_for_supervised_daemon(
        &self,
        timeout: Duration,
    ) -> Result<DaemonStream, IpcError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Ok(stream) = self.try_connect_existing_socket().await {
                return Ok(stream);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(IpcError::new(
                    IpcErrorCode::InternalError,
                    "Timed out waiting for the supervised daemon to publish its endpoint"
                        .to_string(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// An Alive or Unknown owner is never replaced: wait for its endpoint up to the readiness
    /// budget, then report DAEMON_BUSY. Nothing is started, reloaded, or killed.
    async fn wait_for_owner_endpoint(
        &self,
        state: &owner_admission::OwnerState,
    ) -> Result<DaemonStream, IpcError> {
        self.wait_for_supervised_daemon(DAEMON_READY_TIMEOUT)
            .await
            .map_err(|_| {
                daemon_busy(
                    format!("A daemon owner exists but did not answer in time ({state:?})"),
                    "endpointUnavailable",
                    state,
                )
            })
    }

    /// Connects and handshakes, re-reading the published pair once when the attempt that failed
    /// read a pair that straddles two boots.
    ///
    /// The daemon writes its token before it publishes its port, so a reader that reads the token
    /// first and the port second either presents the credential that belongs to the port it
    /// connected to, or presents one that boot rejects. The rejected attempt is never reported as
    /// a request failure, because re-reading both halves is what makes the pair coherent again.
    async fn connect_and_handshake(&self) -> Result<ActiveConnection, IpcError> {
        let mut retirement_deadline = None;
        let mut refreshed_pair = false;
        loop {
            let outcome = if let Some(deadline) = retirement_deadline {
                if tokio::time::Instant::now() >= deadline {
                    return Err(IpcError::new(
                        IpcErrorCode::HostUnavailable,
                        "Daemon handover handshake timed out",
                    ));
                }
                tokio::time::timeout_at(deadline, self.connect_and_handshake_once())
                    .await
                    .map_err(|_| {
                        IpcError::new(
                            IpcErrorCode::HostUnavailable,
                            "Daemon handover handshake timed out",
                        )
                    })?
            } else {
                self.connect_and_handshake_once().await
            };
            match outcome {
                Err(error) if transport_pair_is_stale(&error) && !refreshed_pair => {
                    refreshed_pair = true;
                }
                Err(error)
                    if error
                        .details
                        .as_ref()
                        .is_some_and(|details| details["type"] == "daemonRetired") =>
                {
                    let deadline = *retirement_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_secs(5)
                    });
                    tokio::time::sleep_until(
                        (tokio::time::Instant::now() + Duration::from_millis(50)).min(deadline),
                    )
                    .await;
                }
                outcome => return outcome,
            }
        }
    }

    /// One attempt: the credential is read before the port is, so the token presented can never be
    /// newer than the port it is presented to.
    async fn connect_and_handshake_once(&self) -> Result<ActiveConnection, IpcError> {
        let result = self.connect_and_handshake_attempt().await;
        if let Err(error) = &result {
            report_daemon_busy(error).await;
        }
        result
    }

    async fn connect_and_handshake_attempt(&self) -> Result<ActiveConnection, IpcError> {
        let credential = read_transport_token_for(&self.socket_path);
        let stream = self.connect_or_spawn().await?;
        // A port was published but the credential that authenticates it was not on disk when it
        // was read: the same straddled pair a rejection reports, so re-read both halves instead of
        // connecting with a token that cannot belong to this port.
        #[cfg(not(unix))]
        let credential = Some(credential.ok_or_else(|| {
            transport_pair_stale_error(
                "daemon transport token was not published when its port was read",
            )
        })?);
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let handshake = DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: credential.clone(),
        };
        let mut json = serde_json::to_string(&handshake).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Handshake serialization failed: {e}"),
            )
        })?;
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Handshake write failed: {e}"),
            )
        })?;
        write_half.flush().await.map_err(|e| {
            IpcError::new(
                IpcErrorCode::IoError,
                format!("Handshake flush failed: {e}"),
            )
        })?;

        let mut line = String::new();
        // The endpoint accepted but sent no frame within the handshake wait: the owner is
        // classified, and a live or unidentifiable one is reported busy rather than as an I/O
        // failure. Nothing is started, reloaded or killed on this path.
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
        let Ok(read) = read else {
            return Err(classify_silent_handshake(&self.socket_path).await);
        };
        let bytes_read = read.map_err(|e| {
            IpcError::new(IpcErrorCode::IoError, format!("Handshake read failed: {e}"))
        })?;
        if bytes_read == 0 || line.trim().is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::IoError,
                "Handshake failed: daemon disconnected unexpectedly",
            ));
        }

        let hs_resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Handshake parse failed: {e}"),
            )
        })?;
        // A data connection is admitted only at an equal DAEMON_PROTOCOL_VERSION; no old-wire codec
        // is built. Every cross-version operation goes through the frozen control channel.
        match hs_resp {
            DaemonResponse::HandshakeOk {
                version,
                epoch,
                binary_mtime_ms,
                daemon_version,
                capabilities,
                ..
            } => {
                if version != DAEMON_PROTOCOL_VERSION && self.existing_only.is_some() {
                    return Err(existing_only_mismatch());
                }
                if version != DAEMON_PROTOCOL_VERSION {
                    // Never Shutdown, terminate, retarget or spawn over a live owner of another
                    // protocol: report the pending update and leave the old owner running.
                    drop(reader);
                    drop(write_half);
                    return Err(self.enter_update_pending(daemon_version).await);
                }
                *self.epoch.write() = Some(epoch);
                *self.capability_cache.write() = Some((epoch, capabilities.clone()));
                if self.existing_only.is_none() {
                    self.maybe_trigger_upgrade_if_stale(daemon_version, binary_mtime_ms);
                }
                Ok(ActiveConnection {
                    capabilities,
                    reader,
                    writer: write_half,
                })
            }
            DaemonResponse::ProtocolMismatch { .. } if self.existing_only.is_some() => {
                Err(existing_only_mismatch())
            }
            DaemonResponse::ProtocolMismatch { .. } => {
                drop(reader);
                drop(write_half);
                Err(self.enter_update_pending(None).await)
            }
            DaemonResponse::Error { message, code, .. } => {
                Err(handshake_error_for_response(message, code.as_deref()))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected handshake response from daemon",
            )),
        }
    }

    /// Validates `supervisorId` on a request against the daemon's `supervisorBotsV1`
    /// capability: omits `"default"` for older daemons, refuses non-default bots locally with
    /// `SUPERVISOR_DAEMON_TOO_OLD`, and keeps explicit `"default"` / `<bot>` for `supervisorBotsV1`.
    async fn prepare_supervisor_bot_request(
        &self,
        req: &mut DaemonRequest,
    ) -> Result<(), IpcError> {
        let Some(bot_id) = req.supervisor_id().map(str::to_owned) else {
            return Ok(());
        };
        if !self
            .supports_capability(crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY)
            .await?
        {
            if bot_id != ferryx_hub::supervisor_home::DEFAULT_SUPERVISOR_ID {
                return Err(IpcError::new(
                    IpcErrorCode::Custom("SUPERVISOR_DAEMON_TOO_OLD".into()),
                    format!(
                        "The running Ferryx daemon does not support supervisor bot '{bot_id}'; restart the daemon to update it"
                    ),
                ));
            }
            req.set_supervisor_id(None);
        }
        Ok(())
    }

    pub async fn send_request(&self, mut req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        // The shared connection carries one exchange at a time: a request answered only after a
        // model turn would keep its own cancel, and every read, waiting until the turn ends.
        if answered_after_a_turn(&req) {
            return self.send_request_one_shot(req).await;
        }
        self.prepare_supervisor_bot_request(&mut req).await?;
        self.send_on_connection(&self.connection, req).await
    }

    /// Negotiate on the very connection that sends the optional operation. A predecessor
    /// may omit or refuse the capability query; it never receives an unknown enum variant.
    /// No reconnect/retry after negotiation: a handover must negotiate with the new peer.
    ///
    /// The connection carrying the query is the connection that writes the request, so a
    /// peer that answers with its real capability set is the peer the request reaches.
    async fn negotiated_optional_request(
        &self,
        required: &str,
        mut request: DaemonRequest,
    ) -> Result<Option<DaemonResponse>, IpcError> {
        let mut conn = self.connect_and_handshake().await?;
        if conn.needs_capability_fallback(required) {
            let query = DaemonRequest::GetCapabilities;
            let capabilities = match conn
                .request(&query)
                .await
                .map_err(|error| error.into_ipc_error(&query, false))?
            {
                DaemonResponse::CapabilitiesOk { capabilities } => capabilities,
                DaemonResponse::Error { .. } => return Ok(None),
                _ => {
                    return Err(IpcError::internal(
                        "Unexpected daemon capabilities response",
                    ))
                }
            };
            conn.merge_capabilities(capabilities);
        }
        if !conn.has_capability(required) {
            return Ok(None);
        }
        if let Some(bot_id) = request.supervisor_id().map(str::to_owned) {
            let bots_cap = crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY;
            if conn.needs_capability_fallback(bots_cap) {
                let query = DaemonRequest::GetCapabilities;
                if let DaemonResponse::CapabilitiesOk { capabilities } = conn
                    .request(&query)
                    .await
                    .map_err(|error| error.into_ipc_error(&query, false))?
                {
                    conn.merge_capabilities(capabilities);
                }
            }
            if !conn.has_capability(bots_cap) {
                if bot_id != ferryx_hub::supervisor_home::DEFAULT_SUPERVISOR_ID {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom("SUPERVISOR_DAEMON_TOO_OLD".into()),
                        format!(
                            "The running Ferryx daemon does not support supervisor bot '{bot_id}'; restart the daemon to update it"
                        ),
                    ));
                }
                request.set_supervisor_id(None);
            }
        }
        conn.request(&request)
            .await
            .map(Some)
            .map_err(|error| error.into_ipc_error(&request, true))
    }

    pub async fn lane_lifecycle(
        &self,
        operation: String,
        body: serde_json::Value,
    ) -> Result<Option<DaemonResponse>, IpcError> {
        self.lane_lifecycle_for(operation, body, None).await
    }

    pub async fn lane_lifecycle_for(
        &self,
        operation: String,
        body: serde_json::Value,
        supervisor_id: Option<String>,
    ) -> Result<Option<DaemonResponse>, IpcError> {
        self.negotiated_optional_request(
            crate::daemon::protocol::LANE_LIFECYCLE_CAPABILITY,
            DaemonRequest::LaneLifecycle {
                operation,
                body,
                supervisor_id,
            },
        )
        .await
    }

    /// One team-machine request on a connection that first confirms the daemon advertises
    /// `kind`'s capability. An older daemon is reported as `DAEMON_UPGRADE_REQUIRED` and never
    /// receives a variant it cannot parse.
    async fn team_machine_request(
        &self,
        kind: TeamMachineRequestKind,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        self.negotiated_optional_request(kind.capability(), request)
            .await?
            .ok_or_else(|| {
                IpcError::new(
                    IpcErrorCode::DaemonUpgradeRequired,
                    format!(
                        "The running Ferryx daemon predates {}; it works after the daemon restarts",
                        kind.wire_type()
                    ),
                )
            })
    }

    /// Takes or renews a workload window lease (`ferryx run --window`).
    pub async fn workload_window_acquire(
        &self,
        request: crate::daemon::protocol::WorkloadWindowAcquireReq,
    ) -> Result<crate::daemon::protocol::WorkloadWindowResp, IpcError> {
        match self
            .team_machine_request(
                TeamMachineRequestKind::WorkloadWindowAcquire,
                DaemonRequest::WorkloadWindowAcquire { request },
            )
            .await?
        {
            DaemonResponse::WorkloadWindowOk { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    /// Gives a workload window lease back.
    pub async fn workload_window_release(
        &self,
        request: crate::daemon::protocol::WorkloadWindowReleaseReq,
    ) -> Result<crate::daemon::protocol::WorkloadWindowResp, IpcError> {
        match self
            .team_machine_request(
                TeamMachineRequestKind::WorkloadWindowRelease,
                DaemonRequest::WorkloadWindowRelease { request },
            )
            .await?
        {
            DaemonResponse::WorkloadWindowOk { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    /// One request on its own fresh connection, dropped afterwards: a long reference-chat
    /// mutation never holds the shared general or interactive connection. A read that failed
    /// before any reply is retried once; a mutation that may have been delivered is not.
    pub async fn send_request_one_shot(
        &self,
        mut req: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        self.prepare_supervisor_bot_request(&mut req).await?;
        let retry_safe = request_is_retry_safe(&req);
        let mut conn = self.connect_and_handshake().await?;
        match conn.request(&req).await {
            Ok(resp) => Ok(resp),
            Err(error) if !error.may_have_been_delivered || retry_safe => {
                let mut fresh = self.connect_and_handshake().await?;
                fresh
                    .request(&req)
                    .await
                    .map_err(|error| error.into_ipc_error(&req, !retry_safe))
            }
            Err(error) => Err(error.into_ipc_error(&req, true)),
        }
    }

    /// Tunnel requests get a fresh connection and exactly one delivery attempt.
    /// Reconnection/retry of a tunnel belongs to its daemon registry, not this client.
    async fn tunnel_request(&self, request: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        let mut connection = self.connect_and_handshake().await?;
        connection
            .request(&request)
            .await
            .map_err(|error| error.into_ipc_error(&request, true))
    }

    pub async fn tunnel_start(
        &self,
        request: TunnelStartRequest,
    ) -> Result<TunnelStartResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelStart { request })
            .await?
        {
            DaemonResponse::SshTunnelStart { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_stop(
        &self,
        request: TunnelStopRequest,
    ) -> Result<TunnelStopResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelStop { request })
            .await?
        {
            DaemonResponse::SshTunnelStop { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_list(&self) -> Result<TunnelListResponse, IpcError> {
        match self.tunnel_request(DaemonRequest::SshTunnelList).await? {
            DaemonResponse::SshTunnelList { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_invalidate_host(
        &self,
        request: TunnelInvalidateHostRequest,
    ) -> Result<TunnelInvalidateHostResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelInvalidateHost { request })
            .await?
        {
            DaemonResponse::SshTunnelInvalidateHost { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_specs_save(
        &self,
        request: TunnelSpecsSaveRequest,
    ) -> Result<TunnelSpecsSaveResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelSpecsSave { request })
            .await?
        {
            DaemonResponse::SshTunnelSpecsSave { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_specs_reset(&self) -> Result<TunnelSpecsResetResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelSpecsReset)
            .await?
        {
            DaemonResponse::SshTunnelSpecsReset { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    pub async fn tunnel_forget_host(
        &self,
        request: TunnelForgetHostRequest,
    ) -> Result<TunnelForgetHostResponse, IpcError> {
        match self
            .tunnel_request(DaemonRequest::SshTunnelForgetHost { request })
            .await?
        {
            DaemonResponse::SshTunnelForgetHost { response } => Ok(response),
            response => Err(tunnel_response_error(response)),
        }
    }

    /// The owner speaks another data protocol (todo 9). Nothing is sent over the data protocol and
    /// nothing is shut down, terminated, retargeted or spawned. On Unix the GUI first asks for a
    /// session-preserving upgrade over the control channel (todo 8's RequestUpgrade); only when
    /// that is unsupported, refused, unavailable or fails, and always on Windows, it reads
    /// Inventory, asks the owner once to RetireWhenIdle, and reports DAEMON_UPDATE_PENDING.
    async fn enter_update_pending(&self, running_version: Option<String>) -> IpcError {
        let runtime_dir = self.control_runtime_dir();
        #[cfg(unix)]
        let upgrade = Some(request_upgrade_via_control(&runtime_dir, stage_own_runtime));
        #[cfg(not(unix))]
        let upgrade: Option<std::future::Ready<Result<ControlUpgradeOutcome, String>>> = None;
        // No cache invalidation here: the caller may hold a connection slot lock, and the mismatched
        // connection was never stored. The next request reconnects to whichever owner then answers.
        crate::daemon::update_pending::resolve_mismatch(&runtime_dir, running_version, upgrade)
            .await
            .into_error()
    }

    /// The user confirmed "Restart terminals now" for confirm_live_sessions terminals.
    pub async fn restart_previous_version_terminals(
        &self,
        confirm_live_sessions: u32,
    ) -> Result<crate::daemon::update_pending::RestartOutcome, IpcError> {
        let outcome = crate::daemon::update_pending::restart_terminals(
            &self.control_runtime_dir(),
            confirm_live_sessions,
        )
        .await
        .map_err(IpcError::internal)?;
        if matches!(
            outcome,
            crate::daemon::update_pending::RestartOutcome::Accepted { .. }
        ) {
            self.invalidate_cached_connections().await;
        }
        Ok(outcome)
    }

    /// Re-reads the pending state (after CountChanged) without sending RetireWhenIdle twice.
    pub async fn update_pending_status(&self) -> crate::daemon::update_pending::UpdatePending {
        crate::daemon::update_pending::enter(&self.control_runtime_dir(), None).await
    }

    /// Interactive requests (keystroke writes, resizes) use a dedicated connection so
    /// a long-running request on the shared connection (e.g. a Spawn holding it for
    /// blocking canonicalize + PTY startup) cannot stall queued keystrokes.
    fn remote_connection_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<RemoteSessionSlot>, IpcError> {
        let mut map = self.remote_connections.lock();
        if let Some(slot) = map.get(session_id) {
            if slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    format!("Remote session {session_id} is closed"),
                ));
            }
            slot.active_refs.fetch_add(1, Ordering::SeqCst);
            return Ok(Arc::clone(slot));
        }
        let slot = Arc::new(RemoteSessionSlot {
            connection: Mutex::new(None),
            permits: parking_lot::Mutex::new(ClientQueuePermits {
                allocated_entries: 0,
                allocated_bytes: 0,
            }),
            active_refs: std::sync::atomic::AtomicUsize::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        map.insert(session_id.to_string(), Arc::clone(&slot));
        Ok(slot)
    }

    pub fn remove_remote_connection_for_session(&self, session_id: &str) {
        let mut map = self.remote_connections.lock();
        if let Some(slot) = map.get(session_id) {
            slot.closed.store(true, Ordering::SeqCst);
            if slot.active_refs.load(Ordering::SeqCst) == 0 {
                map.remove(session_id);
            }
        }
    }

    fn local_connection_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<LocalSessionSlot>, IpcError> {
        let mut map = self.local_connections.lock();
        if let Some(slot) = map.get(session_id) {
            if slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    format!("Session {session_id} is closed"),
                ));
            }
            slot.active_refs.fetch_add(1, Ordering::SeqCst);
            return Ok(Arc::clone(slot));
        }
        let slot = Arc::new(LocalSessionSlot {
            connection: Mutex::new(None),
            active_refs: std::sync::atomic::AtomicUsize::new(1),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        map.insert(session_id.to_string(), Arc::clone(&slot));
        Ok(slot)
    }

    pub fn remove_local_connection_for_session(&self, session_id: &str) {
        self.local_control_verified.lock().remove(session_id);
        let mut map = self.local_connections.lock();
        if let Some(slot) = map.get(session_id) {
            slot.closed.store(true, Ordering::SeqCst);
            if slot.active_refs.load(Ordering::SeqCst) == 0 {
                map.remove(session_id);
            }
        }
    }

    async fn send_interactive_request(
        &self,
        req: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        if let DaemonRequest::RemoteWrite { ref session_id, .. }
        | DaemonRequest::RemoteResize { ref session_id, .. } = req
        {
            let session_slot = self.remote_connection_for_session(session_id)?;

            struct ActiveRefGuard<'a> {
                client: &'a DaemonClient,
                session_id: String,
                slot: Arc<RemoteSessionSlot>,
            }
            impl<'a> Drop for ActiveRefGuard<'a> {
                fn drop(&mut self) {
                    let prev = self.slot.active_refs.fetch_sub(1, Ordering::SeqCst);
                    if prev == 1 && self.slot.closed.load(Ordering::SeqCst) {
                        let mut map = self.client.remote_connections.lock();
                        if let Some(cur) = map.get(&self.session_id) {
                            if Arc::ptr_eq(cur, &self.slot) {
                                map.remove(&self.session_id);
                            }
                        }
                    }
                }
            }
            let _ref_guard = ActiveRefGuard {
                client: self,
                session_id: session_id.clone(),
                slot: Arc::clone(&session_slot),
            };

            let req_bytes = match req {
                DaemonRequest::RemoteWrite { ref data, .. } => data.len(),
                _ => 32,
            };

            {
                let mut permits = session_slot.permits.lock();
                if permits.allocated_entries >= CLIENT_MAX_PENDING_OPERATIONS
                    || permits.allocated_bytes + req_bytes > CLIENT_MAX_PENDING_BYTES
                {
                    return Err(IpcError::internal(
                        "Remote control queue is full; input was not queued",
                    )
                    .with_details(serde_json::json!({
                        "kind": "busy",
                        "inputWritten": false,
                    })));
                }
                permits.allocated_entries += 1;
                permits.allocated_bytes += req_bytes;
            }

            struct PermitGuard {
                slot: Arc<RemoteSessionSlot>,
                bytes: usize,
            }
            impl Drop for PermitGuard {
                fn drop(&mut self) {
                    let mut p = self.slot.permits.lock();
                    p.allocated_entries = p.allocated_entries.saturating_sub(1);
                    p.allocated_bytes = p.allocated_bytes.saturating_sub(self.bytes);
                }
            }
            let _permit_guard = PermitGuard {
                slot: Arc::clone(&session_slot),
                bytes: req_bytes,
            };

            let mut slot = session_slot.connection.lock().await;
            if session_slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    "Remote session is closed",
                ));
            }

            let mut conn = slot.take();
            if conn.is_none() {
                conn = Some(self.connect_and_handshake().await?);
            }
            let mut active = conn.expect("connected");
            let timeout = Self::REMOTE_CONTROL_OUTER_TIMEOUT;
            let res = active.request_with_timeout(&req, timeout).await;
            return match res {
                Ok(reply) => {
                    *slot = Some(active);
                    Ok(reply)
                }
                Err(error) => Err(error.into_ipc_error(&req, true)),
            };
        }

        if let DaemonRequest::Write { ref session_id, .. }
        | DaemonRequest::PasteWrite { ref session_id, .. }
        | DaemonRequest::BeginPaste { ref session_id }
        | DaemonRequest::CancelPaste { ref session_id, .. }
        | DaemonRequest::Resize { ref session_id, .. }
        | DaemonRequest::RemoteSessionDetails { ref session_id } = req
        {
            // Per-session connection slots for local Write/Resize isolate
            // cross-session head-of-line blocking (e.g. one stalled local session
            // does not hold a shared mutex for up to 15s and block other sessions).
            // Note explicitly: this isolation fixes cross-session HOL only; the
            // affected session may still overflow or stall during its own 15s timeout.
            // Mutating operations maintain strict at-most-once delivery without retries.
            let session_slot = self.local_connection_for_session(session_id)?;

            struct LocalActiveRefGuard<'a> {
                client: &'a DaemonClient,
                session_id: String,
                slot: Arc<LocalSessionSlot>,
            }
            impl<'a> Drop for LocalActiveRefGuard<'a> {
                fn drop(&mut self) {
                    let prev = self.slot.active_refs.fetch_sub(1, Ordering::SeqCst);
                    if prev == 1 && self.slot.closed.load(Ordering::SeqCst) {
                        let mut map = self.client.local_connections.lock();
                        if let Some(cur) = map.get(&self.session_id) {
                            if Arc::ptr_eq(cur, &self.slot) {
                                map.remove(&self.session_id);
                            }
                        }
                    }
                }
            }
            let _ref_guard = LocalActiveRefGuard {
                client: self,
                session_id: session_id.clone(),
                slot: Arc::clone(&session_slot),
            };

            let mut slot = session_slot.connection.lock().await;
            if session_slot.closed.load(Ordering::SeqCst) {
                return Err(IpcError::new(
                    IpcErrorCode::SessionNotFound,
                    format!("Session {session_id} is closed"),
                ));
            }

            let cached = slot.take();
            let reused = cached.is_some();
            let mut active = match cached {
                Some(active) => active,
                None => self.connect_and_handshake().await?,
            };
            let timeout = std::time::Duration::from_secs(15);
            let mut res = active.request_with_timeout(&req, timeout).await;
            // A failed first write accepted no request bytes and is safe to reconnect.
            // After any send, only replay-safe queries may retry: EOF does not prove
            // that a mutation was not executed.
            if reused
                && res.as_ref().is_err_and(|error| {
                    !error.may_have_been_delivered
                        || (request_is_retry_safe(&req) && error.peer_closed_before_reply)
                })
            {
                active = self.connect_and_handshake().await?;
                res = active.request_with_timeout(&req, timeout).await;
            }
            return match res {
                Ok(reply) => {
                    *slot = Some(active);
                    Ok(reply)
                }
                Err(error) => Err(error.into_ipc_error(&req, true)),
            };
        }

        self.send_on_connection(&self.interactive_connection, req)
            .await
    }

    async fn send_on_connection(
        &self,
        slot: &Arc<Mutex<Option<ActiveConnection>>>,
        req: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        let mut conn_guard = slot.lock().await;
        let retry_safe = request_is_retry_safe(&req);

        // Take the connection out of the slot while awaiting the reply.
        // If this future is cancelled mid-request, `conn` is dropped, closing
        // the socket and preventing an unconsumed response from corrupting the pool.
        let active = conn_guard.take();
        if let Some(mut conn) = active {
            match conn.request(&req).await {
                Ok(resp) => {
                    *conn_guard = Some(conn);
                    return Ok(resp);
                }
                Err(error) => {
                    if !retry_safe {
                        return Err(error.into_ipc_error(&req, true));
                    }
                }
            }
        }

        let mut fresh_conn = self.connect_and_handshake().await?;
        let resp = match fresh_conn.request(&req).await {
            Ok(resp) => resp,
            Err(error) => return Err(error.into_ipc_error(&req, !retry_safe)),
        };
        *conn_guard = Some(fresh_conn);
        Ok(resp)
    }

    async fn send_on_spawn_pool(&self, req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        let _permit = self
            .spawn_connections
            .permits
            .acquire()
            .await
            .map_err(|_| IpcError::internal("Spawn connection pool closed"))?;
        let retry_safe = request_is_retry_safe(&req);

        // Pop an idle connection while awaiting the reply so cancelling this future
        // drops the socket instead of leaving an unconsumed response in the pool.
        let (active, checkout_gen) = self.spawn_connections.take_idle();
        if let Some(mut conn) = active {
            match conn.request(&req).await {
                Ok(resp) => {
                    self.spawn_connections.put_idle(conn, checkout_gen);
                    return Ok(resp);
                }
                Err(error) => {
                    if !retry_safe {
                        return Err(error.into_ipc_error(&req, true));
                    }
                }
            }
        }

        let fresh_gen = self.spawn_connections.current_generation();
        let mut fresh_conn = self.connect_and_handshake().await?;
        let resp = match fresh_conn.request(&req).await {
            Ok(resp) => resp,
            Err(error) => return Err(error.into_ipc_error(&req, !retry_safe)),
        };
        self.spawn_connections.put_idle(fresh_conn, fresh_gen);
        Ok(resp)
    }

    pub async fn sync_desktop_local_projects(
        &self,
        projects: Vec<crate::remote::workspace_catalog::DesktopLocalProject>,
    ) -> Result<(), IpcError> {
        match self
            .send_request(DaemonRequest::SyncDesktopLocalProjects { projects })
            .await?
        {
            DaemonResponse::RegisterWorkspaceOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn list_catalog_projects(
        &self,
    ) -> Result<Vec<crate::remote::workspace_catalog::CatalogProject>, IpcError> {
        match self
            .send_request(DaemonRequest::ListCatalogProjects)
            .await?
        {
            DaemonResponse::CatalogProjectsOk { projects } => Ok(projects),
            DaemonResponse::Error {
                code: None,
                message,
                ..
            } => Err(close_workspace_sessions_capability_error(
                message,
                self.supports_close_workspace_sessions().await,
            )),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn sync_desktop_sidebar(&self, model: serde_json::Value) -> Result<u64, IpcError> {
        match self
            .send_request(DaemonRequest::SyncDesktopSidebar { model })
            .await?
        {
            DaemonResponse::SyncDesktopSidebarOk { revision } => Ok(revision),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map_or(IpcErrorCode::InternalError, IpcErrorCode::from_code_str),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn register_workspace(
        &self,
        workspace_id: &str,
        repo_root: &str,
    ) -> Result<(), IpcError> {
        // Registration precedes every spawn, so it rides the spawn pool: concurrent batch
        // spawns must not serialize on the shared general connection here.
        let resp = self
            .send_on_spawn_pool(DaemonRequest::RegisterWorkspace {
                workspace_id: workspace_id.to_string(),
                repo_root: repo_root.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::RegisterWorkspaceOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Ends every live PTY the daemon owns for the workspace and keeps its
    /// catalog row (idempotent). An older daemon cannot parse the request.
    pub async fn close_workspace_sessions(&self, workspace_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::CloseWorkspaceSessions {
                workspace_id: workspace_id.to_string(),
            })
            .await?;
        // Only a code-less error needs the capability to tell an older daemon from a failure.
        let advertised = !matches!(resp, DaemonResponse::Error { code: None, .. })
            || self.supports_close_workspace_sessions().await;
        close_workspace_sessions_reply(resp, advertised)
    }

    /// Revokes a workspace binding in the daemon (idempotent: an unknown
    /// workspace unregisters as success). Also terminates every live PTY the
    /// daemon owns for the workspace, so remote clients cannot keep using an
    /// already-spawned session of a project the user removed.
    pub async fn unregister_workspace(&self, workspace_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::UnregisterWorkspace {
                workspace_id: workspace_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::UnregisterWorkspaceOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub(crate) async fn spawn_terminal(
        &self,
        client_request_id: String,
        workspace_id: String,
        options: crate::daemon::session_service::SpawnOptions,
    ) -> Result<String, IpcError> {
        Ok(self
            .spawn_terminal_with_startup(client_request_id, workspace_id, options, None, None)
            .await?
            .session_id)
    }

    /// Reads one workspace's layout document. With `after_revision` the daemon parks until the
    /// stored revision is newer (long-poll), then answers with whatever it has. `worktree_key`
    /// selects one worktree bucket; `None` is the workspace-level document.
    pub async fn layout_get(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        after_revision: Option<u64>,
    ) -> Result<crate::remote::machine_protocol::SharedLayout, IpcError> {
        // One shot: a long-poll parks up to 25 s and must not hold the shared connection.
        match self
            .send_request_one_shot(DaemonRequest::LayoutGet {
                workspace_id: workspace_id.to_owned(),
                worktree_key: worktree_key.map(str::to_owned),
                after_revision,
            })
            .await?
        {
            DaemonResponse::LayoutOk { layout } => Ok(layout),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// Publishes a layout document. A stale base is a domain answer, not a failure: the caller
    /// receives the stored document with `conflict` set and rebases onto it.
    pub async fn layout_put(
        &self,
        workspace_id: &str,
        worktree_key: Option<&str>,
        base_revision: u64,
        tabs: Vec<crate::remote::machine_protocol::SharedTab>,
    ) -> Result<crate::remote::machine_protocol::LayoutPutOutcome, IpcError> {
        match self
            .send_request(DaemonRequest::LayoutPut {
                workspace_id: workspace_id.to_owned(),
                worktree_key: worktree_key.map(str::to_owned),
                base_revision,
                tabs,
            })
            .await?
        {
            DaemonResponse::LayoutOk { layout } => {
                Ok(crate::remote::machine_protocol::LayoutPutOutcome {
                    layout,
                    conflict: false,
                })
            }
            DaemonResponse::LayoutConflict { layout } => {
                Ok(crate::remote::machine_protocol::LayoutPutOutcome {
                    layout,
                    conflict: true,
                })
            }
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub(crate) async fn spawn_terminal_with_startup(
        &self,
        client_request_id: String,
        workspace_id: String,
        options: crate::daemon::session_service::SpawnOptions,
        startup: Option<TerminalStartup>,
        session_id: Option<String>,
    ) -> Result<DaemonSpawnResult, IpcError> {
        let crate::daemon::session_service::SpawnOptions {
            worktree,
            cwd,
            cols,
            rows,
            shell,
        } = options;
        let resp = self
            .send_on_spawn_pool(DaemonRequest::Spawn {
                client_request_id,
                workspace_id,
                worktree,
                cwd,
                cols,
                rows,
                shell,
                startup,
                local_split: None,
                session_id,
            })
            .await?;

        match resp {
            DaemonResponse::SpawnOk {
                session_id,
                epoch,
                session,
            } => Ok(DaemonSpawnResult {
                session_id,
                epoch,
                session,
            }),
            DaemonResponse::AgentResumeInvalid { message } => Err(IpcError::new(
                IpcErrorCode::AgentResumeInvalid,
                "Agent resume startup validation failed",
            )
            .with_details(serde_json::json!({
                "reason": message,
            }))),
            DaemonResponse::AgentSessionConflict {
                agent_type,
                provider_key,
                provider_id,
                existing_session_id,
            } => Err(IpcError::new(
                IpcErrorCode::AgentSessionConflict,
                "Agent provider session is already owned by another terminal",
            )
            .with_details(serde_json::json!({
                "agentType": agent_type,
                "providerKey": provider_key,
                "providerId": provider_id,
                "existingSessionId": existing_session_id,
            }))),
            DaemonResponse::ProtocolMismatch {
                expected_version,
                received_version,
            } => Err(daemon_protocol_mismatch_error(
                expected_version,
                received_version,
            )),
            // Keep the daemon's structured code (e.g. SESSION_ID_CONFLICT, INVALID_ARGUMENT).
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Old daemons answer an unknown request with an uncoded Error; that is a protocol gap,
    /// never evidence of a local shell, so it must not fall back to a local save.
    pub async fn detect_manual_ssh(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::terminal::manual_ssh::ManualSshProcess>, IpcError> {
        let resp = self
            .send_request(DaemonRequest::DetectManualSsh {
                session_id: session_id.to_string(),
            })
            .await?;
        manual_ssh_response(resp)
    }

    pub async fn describe_session(
        &self,
        session_id: &str,
    ) -> Result<DaemonSessionDetails, IpcError> {
        let resp = self
            .send_request(DaemonRequest::DescribeSession {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::DescribeSessionOk { session, .. } => Ok(session),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn describe_session_identity(
        &self,
        session_id: &str,
    ) -> Result<(DaemonSessionDetails, Option<String>), IpcError> {
        match self
            .send_request(DaemonRequest::DescribeSession {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::DescribeSessionOk {
                session,
                daemon_epoch,
            } => Ok((session, daemon_epoch)),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                error.details = details;
                Err(error)
            }
            _ => Err(IpcError::internal(
                "Unexpected identity description response",
            )),
        }
    }

    pub async fn discover_agent_session(
        &self,
        session_id: &str,
        agent_type: &str,
    ) -> Result<Option<String>, IpcError> {
        match self
            .send_request(DaemonRequest::DiscoverAgentSession {
                session_id: session_id.to_string(),
                agent_type: agent_type.to_string(),
            })
            .await?
        {
            DaemonResponse::DiscoverAgentSessionOk {
                provider_session_id,
            } => Ok(provider_session_id),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected daemon agent-session discovery response",
            )),
        }
    }

    pub async fn reset_agent_state(&self, session_id: &str) -> Result<(), IpcError> {
        match self
            .send_request(DaemonRequest::ResetAgentState {
                session_id: session_id.to_string(),
            })
            .await?
        {
            DaemonResponse::ResetAgentStateOk => Ok(()),
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected daemon reset agent state response",
            )),
        }
    }

    /// Drops the session's OSC 7501 `done`/`error` outcome once the user has seen it.
    pub async fn acknowledge_agent_outcome(&self, session_id: &str) -> Result<(), IpcError> {
        self.acknowledge_agent_outcome_episode(session_id, None)
            .await
    }

    pub async fn acknowledge_agent_outcome_episode(
        &self,
        session_id: &str,
        expected_episode: Option<String>,
    ) -> Result<(), IpcError> {
        acknowledge_outcome_response(
            self.send_request(DaemonRequest::AcknowledgeAgentOutcome {
                session_id: session_id.to_string(),
                expected_episode,
            })
            .await?,
        )
    }

    /// Streams desktop-directed remote events (the gateway lives in the daemon,
    /// so this is the only path a remote-issued request has to reach the GUI).
    /// The returned receiver closes when the daemon goes away.
    pub async fn subscribe_remote_events(
        &self,
    ) -> Result<mpsc::Receiver<DaemonRemoteEvent>, IpcError> {
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;

        {
            let req = DaemonRequest::SubscribeRemoteEvents;
            let mut json = serde_json::to_string(&req).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Remote event subscription serialization failed: {e}"),
                )
            })?;
            json.push('\n');
            write_half.write_all(json.as_bytes()).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Remote event subscription write failed: {e}"),
                )
            })?;
            write_half.flush().await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Remote event subscription flush failed: {e}"),
                )
            })?;

            let mut line = String::new();
            let bytes_read = reader.read_line(&mut line).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("Remote event subscription read failed: {e}"),
                )
            })?;
            if bytes_read == 0 {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "Remote event subscription failed: daemon disconnected",
                ));
            }
            let resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("Remote event subscription parse failed: {e}"),
                )
            })?;
            match resp {
                DaemonResponse::SubscribeRemoteEventsOk => {}
                DaemonResponse::Error { message, .. } => {
                    return Err(IpcError::new(IpcErrorCode::InternalError, message));
                }
                other => {
                    return Err(IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("Unexpected daemon response for remote events: {other:?}"),
                    ));
                }
            }
        }

        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            // Held open for the stream's life: the daemon reads EOF on it as "the desktop is gone".
            let _write_half = write_half;
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                if let Ok(event) = serde_json::from_str::<DaemonRemoteEvent>(line.trim()) {
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
                line.clear();
            }
        });

        Ok(rx)
    }

    pub async fn subscribe_dag(
        &self,
        workspace_id: &str,
        project_path: &str,
    ) -> Result<mpsc::Receiver<DaemonStreamMessage<'static>>, IpcError> {
        self.subscribe_dag_bound(workspace_id, project_path, None)
            .await
    }

    /// Opens the message stream of one browser tab on a paired host: a sender for the client's
    /// text messages and a receiver for the host's. Dropping both closes the host's socket.
    pub async fn attach_paired_browser(
        &self,
        host_id: String,
        generation: crate::scoped_contracts::Epoch,
        browser_id: String,
    ) -> Result<PairedBrowserMessages, crate::paired_host::client::ClientError> {
        use tokio::io::AsyncReadExt;
        let failed = |code: &str| crate::paired_host::client::ClientError {
            code: code.to_owned(),
            machine_error: None,
            request_id: None,
            ambiguous: false,
        };
        let unavailable = || failed("DAEMON_UNAVAILABLE");
        let ActiveConnection {
            mut reader,
            mut writer,
            ..
        } = self
            .connect_and_handshake()
            .await
            .map_err(|_| unavailable())?;
        let mut line = String::new();
        for request in [
            DaemonRequest::GetCapabilities,
            DaemonRequest::PairedBrowserAttach {
                host_id,
                generation,
                browser_id,
            },
        ] {
            let mut json = serde_json::to_vec(&request).map_err(|_| failed("INVALID_REQUEST"))?;
            json.push(b'\n');
            writer.write_all(&json).await.map_err(|_| unavailable())?;
            writer.flush().await.map_err(|_| unavailable())?;
            line.clear();
            reader
                .read_line(&mut line)
                .await
                .map_err(|_| unavailable())?;
            match serde_json::from_str(line.trim()).map_err(|_| unavailable())? {
                DaemonResponse::CapabilitiesOk { capabilities } => {
                    if !capabilities
                        .iter()
                        .any(|c| c == super::protocol::PAIRED_BROWSER_CAPABILITY)
                    {
                        return Err(failed("DAEMON_UPDATE_REQUIRED"));
                    }
                }
                DaemonResponse::PairedBrowserAttachOk => {}
                DaemonResponse::PairedHostOperationError { error } => return Err(error),
                _ => return Err(unavailable()),
            }
        }

        let (incoming_tx, incoming) = mpsc::channel(8);
        let (outgoing, mut outgoing_rx) = mpsc::channel::<String>(64);
        tokio::spawn(async move {
            while let Some(text) = outgoing_rx.recv().await {
                let Ok(len) = u32::try_from(text.len()) else {
                    break;
                };
                let mut frame = Vec::with_capacity(5 + text.len());
                frame.push(0x02);
                frame.extend_from_slice(&len.to_be_bytes());
                frame.extend_from_slice(text.as_bytes());
                if writer.write_all(&frame).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            loop {
                let frame = async {
                    let mut header = [0u8; 5];
                    reader.read_exact(&mut header).await.ok()?;
                    let len =
                        u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
                    if header[0] == 0x00
                        || len > crate::paired_host::client::BROWSER_MAX_FRAME_BYTES
                    {
                        return None;
                    }
                    // The kind byte stays in front of the payload for the renderer.
                    let mut message = vec![0u8; 1 + len];
                    message[0] = header[0];
                    reader.read_exact(&mut message[1..]).await.ok()?;
                    Some(message)
                };
                let message = tokio::select! {
                    _ = incoming_tx.closed() => break,
                    message = frame => message,
                };
                let Some(message) = message else { break };
                if incoming_tx.send(message).await.is_err() {
                    break;
                }
            }
        });
        Ok(PairedBrowserMessages { outgoing, incoming })
    }

    /// Opens a `SubscribeGrid` frame stream and the sender for its resizes. `None`: this daemon
    /// predates `gridFramesV1`, and nothing but the capability query was sent to it.
    pub async fn subscribe_grid(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Option<GridSubscription>, IpcError> {
        let ActiveConnection {
            mut reader,
            mut writer,
            ..
        } = self.connect_and_handshake().await?;
        let mut line = String::new();
        for request in [
            DaemonRequest::GetCapabilities,
            DaemonRequest::SubscribeGrid {
                session_id: session_id.to_string(),
                cols,
                rows,
            },
        ] {
            let mut json =
                serde_json::to_vec(&request).map_err(|e| IpcError::internal(e.to_string()))?;
            json.push(b'\n');
            writer
                .write_all(&json)
                .await
                .map_err(|e| IpcError::internal(e.to_string()))?;
            writer
                .flush()
                .await
                .map_err(|e| IpcError::internal(e.to_string()))?;
            line.clear();
            reader
                .read_line(&mut line)
                .await
                .map_err(|e| IpcError::internal(e.to_string()))?;
            let response: DaemonResponse =
                serde_json::from_str(line.trim()).map_err(|e| IpcError::internal(e.to_string()))?;
            match response {
                DaemonResponse::CapabilitiesOk { capabilities } => {
                    if !capabilities
                        .iter()
                        .any(|c| c == super::protocol::GRID_FRAMES_CAPABILITY)
                    {
                        return Ok(None);
                    }
                }
                DaemonResponse::SubscribeGridOk => {}
                other => {
                    return Err(IpcError::internal(format!(
                        "Grid subscription rejected: {other:?}"
                    )))
                }
            }
        }
        let (tx, rx) = mpsc::channel(8);
        let (control_tx, mut controls) = mpsc::channel::<(u16, u16)>(8);
        tokio::spawn(async move {
            loop {
                line.clear();
                tokio::select! {
                    _ = tx.closed() => break,
                    control = controls.recv() => {
                        let Some((cols, rows)) = control else { break; };
                        let Ok(mut json) = serde_json::to_vec(&super::protocol::GridResize { cols, rows }) else { break; };
                        json.push(b'\n');
                        if writer.write_all(&json).await.is_err() || writer.flush().await.is_err() { break; }
                    }
                    read = reader.read_line(&mut line) => {
                        if !matches!(read, Ok(n) if n > 0) { break; }
                        let Ok(frame) = serde_json::from_str::<crate::remote::protocol::RemoteGridFrame>(line.trim()) else { break; };
                        if tx.send(frame).await.is_err() { break; }
                    }
                }
            }
        });
        Ok(Some((rx, control_tx)))
    }

    /// Subscribes with an optional paired binding. With a binding the daemon streams
    /// from the authenticated remote host rather than scanning `project_path` locally.
    /// Reads whether the daemon's mail store exists on disk and whether it is open, without
    /// creating `mail.db` or prompting the OS keystore. Returns `None` if an older daemon does
    /// not support `MailStatus`.
    pub async fn mail_status(
        &self,
    ) -> Result<Option<crate::daemon::mail_service::MailStatus>, IpcError> {
        match self.send_request_one_shot(DaemonRequest::MailStatus).await {
            Ok(DaemonResponse::MailStatusOk { configured, opened }) => {
                Ok(Some(crate::daemon::mail_service::MailStatus {
                    configured,
                    opened,
                }))
            }
            Ok(DaemonResponse::Error { code: None, .. }) => Ok(None),
            Ok(DaemonResponse::Error {
                message,
                code: Some(code),
                details,
            }) => {
                let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
                error.details = details;
                Err(error)
            }
            Ok(_) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Opens the daemon's mail event stream. The receiver ends when the daemon closes it or
    /// the receiver is dropped. `None`: this daemon predates the mail backend.
    pub async fn subscribe_mail(
        &self,
    ) -> Result<Option<mpsc::Receiver<ferryx_mail::host::MailEvent>>, IpcError> {
        self.subscribe_mail_request(DaemonRequest::SubscribeMail)
            .await
    }

    /// Passively opens the daemon's mail event stream without creating `mail.db` or prompting the
    /// OS keystore when Mail has never been configured on this machine.
    pub async fn subscribe_mail_passive(
        &self,
    ) -> Result<Option<mpsc::Receiver<ferryx_mail::host::MailEvent>>, IpcError> {
        self.subscribe_mail_request(DaemonRequest::SubscribeMailPassive)
            .await
    }

    async fn subscribe_mail_request(
        &self,
        subscribe_req: DaemonRequest,
    ) -> Result<Option<mpsc::Receiver<ferryx_mail::host::MailEvent>>, IpcError> {
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;
        let exchange = |req: &DaemonRequest| {
            let mut json = serde_json::to_string(req).unwrap_or_default();
            json.push('\n');
            json
        };
        let io = |e: std::io::Error| {
            IpcError::new(IpcErrorCode::IoError, format!("mail subscription: {e}"))
        };
        let mut line = String::new();
        let is_passive = matches!(subscribe_req, DaemonRequest::SubscribeMailPassive);
        for req in [DaemonRequest::GetCapabilities, subscribe_req] {
            write_half
                .write_all(exchange(&req).as_bytes())
                .await
                .map_err(io)?;
            write_half.flush().await.map_err(io)?;
            line.clear();
            if reader.read_line(&mut line).await.map_err(io)? == 0 {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "mail subscription: daemon disconnected",
                ));
            }
            let response: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("mail subscription parse failed: {e}"),
                )
            })?;
            match response {
                DaemonResponse::CapabilitiesOk { capabilities } => {
                    if !capabilities
                        .iter()
                        .any(|c| c == crate::daemon::mail_service::MAIL_CAPABILITY)
                    {
                        return Ok(None);
                    }
                }
                DaemonResponse::SubscribeMailOk => {}
                DaemonResponse::Error { code: None, .. } if is_passive => {
                    // Older daemon that knows `mailV1` but predates `SubscribeMailPassive`.
                    return Ok(None);
                }
                DaemonResponse::Error {
                    message,
                    code,
                    details,
                } => {
                    let mut error = IpcError::new(
                        code.as_deref()
                            .map(IpcErrorCode::from_code_str)
                            .unwrap_or(IpcErrorCode::InternalError),
                        message,
                    );
                    error.details = details;
                    return Err(error);
                }
                other => {
                    return Err(IpcError::internal(format!(
                        "Unexpected daemon response for mail subscription: {other:?}"
                    )));
                }
            }
        }
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            let _write_half = write_half;
            loop {
                line.clear();
                tokio::select! {
                    biased;
                    _ = tx.closed() => break,
                    read = reader.read_line(&mut line) => {
                        if !matches!(read, Ok(n) if n > 0) {
                            break;
                        }
                        if let Ok(DaemonStreamMessage::Mail { event }) =
                            serde_json::from_str::<DaemonStreamMessage<'static>>(line.trim())
                        {
                            if tx.send(event).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        Ok(Some(rx))
    }

    pub async fn subscribe_dag_bound(
        &self,
        workspace_id: &str,
        project_path: &str,
        paired: Option<crate::daemon::protocol::PairedDagBinding>,
    ) -> Result<mpsc::Receiver<DaemonStreamMessage<'static>>, IpcError> {
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;

        {
            let req = DaemonRequest::SubscribeDag {
                workspace_id: workspace_id.to_string(),
                project_path: project_path.to_string(),
                paired,
            };
            let mut json = serde_json::to_string(&req).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("DAG subscription serialization failed: {e}"),
                )
            })?;
            json.push('\n');
            write_half.write_all(json.as_bytes()).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("DAG subscription write failed: {e}"),
                )
            })?;
            write_half.flush().await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("DAG subscription flush failed: {e}"),
                )
            })?;

            let mut line = String::new();
            let bytes_read = reader.read_line(&mut line).await.map_err(|e| {
                IpcError::new(
                    IpcErrorCode::IoError,
                    format!("DAG subscription read failed: {e}"),
                )
            })?;
            if bytes_read == 0 {
                return Err(IpcError::new(
                    IpcErrorCode::IoError,
                    "DAG subscription failed: daemon disconnected",
                ));
            }
            let resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::ParseError,
                    format!("DAG subscription parse failed: {e}"),
                )
            })?;
            match resp {
                DaemonResponse::SubscribeDagOk => {}
                DaemonResponse::Error { message, .. } => {
                    return Err(IpcError::new(IpcErrorCode::InternalError, message));
                }
                other => {
                    return Err(IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("Unexpected daemon response for DAG subscription: {other:?}"),
                    ));
                }
            }
        }

        let (tx, rx) = mpsc::channel(64);
        let unsubscribe = DaemonRequest::UnsubscribeDag {
            workspace_id: workspace_id.to_string(),
            project_path: project_path.to_string(),
        };
        tokio::spawn(async move {
            let mut line = String::new();
            // Consumer-driven cancellation must not wait for the next stream frame:
            // `tx.closed()` resolves as soon as the receiver is dropped, even while the
            // socket is idle.
            let cancelled = loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => break true,
                    read = reader.read_line(&mut line) => {
                        match read {
                            Ok(0) | Err(_) => break false,
                            Ok(_) => {}
                        }
                        if let Ok(msg) =
                            serde_json::from_str::<DaemonStreamMessage<'static>>(line.trim())
                        {
                            if tx.send(msg).await.is_err() {
                                break true;
                            }
                        }
                        line.clear();
                    }
                }
            };

            if cancelled {
                if let Ok(mut json) = serde_json::to_string(&unsubscribe) {
                    json.push('\n');
                    let _ = write_half.write_all(json.as_bytes()).await;
                    let _ = write_half.flush().await;
                }
            }
            // Dropping both halves closes the owned connection so the daemon side
            // observes EOF even if the unsubscribe write failed.
            drop(write_half);
            drop(reader);
        });

        Ok(rx)
    }

    pub async fn attach(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<DaemonAttachment, IpcError> {
        self.attach_stream_with_options(session_id, after_sequence, false, false)
            .await
    }

    /// Attaches a native terminal emulator surface that takes over live VT query replies
    /// (DSR/CPR, DA, DECRQM, etc.) from the daemon's screen mirror for this session.
    pub async fn attach_native(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
    ) -> Result<DaemonAttachment, IpcError> {
        self.attach_stream_with_options(session_id, after_sequence, false, true)
            .await
    }

    /// Attaches like [`Self::attach`]; with `control_only` the stream carries every non-output
    /// frame and no `Output`. Only meaningful against a daemon that [`Self::supports_control_stream`];
    /// an older one ignores the flag and streams output as before.
    pub async fn attach_stream(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        control_only: bool,
    ) -> Result<DaemonAttachment, IpcError> {
        self.attach_stream_with_options(session_id, after_sequence, control_only, false)
            .await
    }

    async fn attach_stream_with_options(
        &self,
        session_id: &str,
        after_sequence: Option<u64>,
        control_only: bool,
        handles_vt_queries: bool,
    ) -> Result<DaemonAttachment, IpcError> {
        // The same bounded handshake every request connection uses: a silent owner is reported
        // within the handshake wait, a retiring one is retried, and a mismatched one enters the
        // update-pending path.
        let ActiveConnection {
            mut reader,
            writer: mut write_half,
            ..
        } = self.connect_and_handshake().await?;
        let mut line = String::new();

        // Binary frames are asked for unconditionally: the daemon switches only when its
        // `AttachOk` acknowledges them, so an older daemon or a legacy-peer route stays on JSON.
        // The history is asked for once, as segments; an older daemon sends it flat as well.
        let attach_req = DaemonRequest::Attach {
            session_id: session_id.to_string(),
            after_sequence,
            control_only,
            binary_output: true,
            handles_vt_queries,
            history_as_segments: true,
        };
        let mut attach_json = serde_json::to_string(&attach_req).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Attach serialization failed: {e}"),
            )
        })?;
        attach_json.push('\n');
        write_half
            .write_all(attach_json.as_bytes())
            .await
            .map_err(|e| {
                IpcError::new(IpcErrorCode::IoError, format!("Attach write failed: {e}"))
            })?;
        write_half.flush().await.map_err(|e| {
            IpcError::new(IpcErrorCode::IoError, format!("Attach flush failed: {e}"))
        })?;

        line.clear();
        let bytes_read = reader.read_line(&mut line).await.map_err(|e| {
            IpcError::new(IpcErrorCode::IoError, format!("Attach read failed: {e}"))
        })?;
        if bytes_read == 0 || line.trim().is_empty() {
            return Err(IpcError::new(
                IpcErrorCode::IoError,
                "Attach failed: daemon disconnected unexpectedly",
            ));
        }

        let attach_resp: DaemonResponse = serde_json::from_str(line.trim()).map_err(|e| {
            IpcError::new(
                IpcErrorCode::ParseError,
                format!("Attach parse failed: {e}"),
            )
        })?;

        match attach_resp {
            DaemonResponse::AttachOk {
                epoch,
                session_id: resp_session_id,
                start_sequence,
                end_sequence,
                gap,
                mut history,
                pty_cols,
                pty_rows,
                mut history_segments,
                remote_generation,
                binary_output,
                vt_query_ownership,
            } => {
                restore_segmented_history(&mut history, &mut history_segments);
                let segments = history_segments
                    .into_iter()
                    .map(|wire| crate::terminal::output_hub::HistorySegment {
                        cols: wire.cols,
                        rows: wire.rows,
                        bytes: wire.bytes.to_vec(),
                    })
                    .collect();

                let (rx, task) = spawn_attach_stream_reader(
                    reader,
                    write_half,
                    resp_session_id.clone(),
                    binary_output,
                );

                Ok(DaemonAttachment {
                    session_id: resp_session_id,
                    epoch,
                    start_sequence,
                    end_sequence,
                    gap,
                    history,
                    history_segments: segments,
                    pty_cols,
                    pty_rows,
                    remote_generation,
                    vt_query_ownership,
                    messages: rx,
                    stream_task: task,
                })
            }
            DaemonResponse::Error {
                message,
                code,
                details,
            } => Err(parse_attach_error_response(
                message, code, details, session_id,
            )),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response for attach",
            )),
        }
    }

    pub async fn remote_session_status(
        &self,
        session_id: &str,
    ) -> Result<DaemonResponse, IpcError> {
        self.send_request(DaemonRequest::RemoteSessionDetails {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn retry_remote_session(&self, session_id: &str) -> Result<DaemonResponse, IpcError> {
        self.send_request(DaemonRequest::RetryRemoteSession {
            session_id: session_id.into(),
        })
        .await
    }

    // Never infer a remote generation after an await. Generation-less platform
    // callbacks are local-only; remote panes must supply their observed generation.
    async fn require_local_control(&self, session_id: &str) -> Result<(), IpcError> {
        // A session classified local stays local for the life of the daemon epoch that
        // classified it, so per-keystroke writes skip the classification round trip.
        let epoch = self.epoch();
        if epoch.is_some() && self.local_control_verified.lock().get(session_id).copied() == epoch {
            return Ok(());
        }
        match self
            .send_interactive_request(DaemonRequest::RemoteSessionDetails {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::RemoteSessionDetailsOk { details: None, .. } => {
                // Recorded against the epoch the reply came from: the handshake that carried it
                // set the client's epoch before the classification was sent.
                if let Some(epoch) = self.epoch() {
                    self.local_control_verified
                        .lock()
                        .insert(session_id.to_string(), epoch);
                }
                Ok(())
            }
            DaemonResponse::RemoteSessionDetailsOk {
                details: Some(_), ..
            } => Err(IpcError::internal(
                "Remote input requires the generation observed at input time",
            )
            .with_details(serde_json::json!({"kind":"staleGeneration", "inputWritten":false}))),
            DaemonResponse::RemoteSessionError { failure } => {
                Err(IpcError::internal(failure.to_string()).with_details(
                    serde_json::to_value(failure)
                        .map_err(|error| IpcError::internal(error.to_string()))?,
                ))
            }
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected remote session classification response",
            )),
        }
    }

    pub async fn write_terminal_at_generation(
        &self,
        session_id: &str,
        generation: Option<u64>,
        data: Vec<u8>,
    ) -> Result<(), IpcError> {
        match generation {
            Some(generation) => crate::ipc::terminal::remote_control_result(
                self.send_interactive_request(DaemonRequest::RemoteWrite {
                    session_id: session_id.into(),
                    generation,
                    data,
                })
                .await?,
            ),
            None => self.write_terminal(session_id, data).await,
        }
    }

    pub async fn resize_terminal_at_generation(
        &self,
        session_id: &str,
        generation: Option<u64>,
        cols: u16,
        rows: u16,
    ) -> Result<(), IpcError> {
        match generation {
            Some(generation) => crate::ipc::terminal::remote_control_result(
                self.send_interactive_request(DaemonRequest::RemoteResize {
                    session_id: session_id.into(),
                    generation,
                    cols,
                    rows,
                })
                .await?,
            ),
            None => self.resize_terminal(session_id, cols, rows).await,
        }
    }

    /// Sends a local write or resize, resending it while the daemon refuses it HANDOVER_BUSY
    /// (a commit is being decided and nothing was written), up to the retry budget.
    async fn send_local_control(&self, req: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        let deadline = tokio::time::Instant::now() + HANDOVER_BUSY_RETRY_BUDGET;
        let mut backoff = Duration::from_millis(10);
        loop {
            let response = self.send_interactive_request(req.clone()).await?;
            let now = tokio::time::Instant::now();
            if !is_handover_busy(&response) || now >= deadline {
                return Ok(response);
            }
            tokio::time::sleep_until((now + backoff).min(deadline)).await;
            backoff = (backoff * 2).min(Duration::from_millis(200));
        }
    }

    pub async fn write_terminal(&self, session_id: &str, data: Vec<u8>) -> Result<(), IpcError> {
        self.require_local_control(session_id).await?;
        let resp = self
            .send_local_control(DaemonRequest::Write {
                session_id: session_id.to_string(),
                data,
            })
            .await?;

        match resp {
            DaemonResponse::WriteOk => Ok(()),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                let mut error = local_control_error(message, code);
                if details.is_some() {
                    error.details = details;
                }
                Err(error)
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Queries afresh like the other capability helpers; tunnel support is never cached.
    pub async fn supports_ssh_tunnel(&self) -> bool {
        matches!(
            self.send_request(DaemonRequest::GetCapabilities).await,
            Ok(DaemonResponse::CapabilitiesOk { capabilities })
                if capabilities.iter().any(|c| c == crate::daemon::protocol::SSH_TUNNEL_CAPABILITY)
        )
    }

    /// The answer for `capability` from the capability set of the current daemon epoch, or
    /// `None` when that set is missing, belongs to another epoch, or cannot decide it (a legacy
    /// daemon that does not advertise its full set in the handshake).
    fn cached_capability(&self, capability: &str) -> Option<bool> {
        let current = self.epoch()?;
        let cache = self.capability_cache.read();
        let (epoch, capabilities) = cache.as_ref()?;
        if *epoch != current {
            return None;
        }
        if capabilities.iter().any(|c| c == capability) {
            return Some(true);
        }
        capabilities
            .iter()
            .any(|c| c == HANDSHAKE_FULL_CAPABILITIES_V1)
            .then_some(false)
    }

    /// Never takes the shared `connection` lock: a paste probes this before its first byte, and
    /// the keys typed after it wait for the paste, so a capability check must not queue behind
    /// an unrelated request in flight on that connection. A miss handshakes on its own
    /// connection, which refreshes the cache for the daemon's epoch.
    async fn supports_capability(&self, capability: &str) -> Result<bool, IpcError> {
        if let Some(supported) = self.cached_capability(capability) {
            return Ok(supported);
        }
        let mut conn = self.connect_and_handshake().await?;
        // The handshake just recorded this epoch; no await separates the two reads.
        let epoch = self.epoch();
        if !conn.needs_capability_fallback(capability) {
            return Ok(conn.has_capability(capability));
        }

        let req = DaemonRequest::GetCapabilities;
        match conn
            .request(&req)
            .await
            .map_err(|error| error.into_ipc_error(&req, false))?
        {
            DaemonResponse::CapabilitiesOk { capabilities } => {
                conn.merge_capabilities(capabilities);
                if let Some(epoch) = epoch {
                    *self.capability_cache.write() = Some((epoch, conn.capabilities.clone()));
                }
                Ok(conn.has_capability(capability))
            }
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal(
                "Unexpected daemon capabilities response",
            )),
        }
    }

    /// Whether the daemon serves identified, cancellable pastes (`PasteWrite`/`CancelPaste`).
    /// An older daemon, or one that cannot answer, is treated as not supporting them.
    pub async fn supports_paste_cancel(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::PASTE_CANCEL_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon advertises `capability`. An older daemon, or one that cannot answer,
    /// is treated as not supporting it.
    pub async fn supports_capability_or_false(&self, capability: &str) -> bool {
        self.supports_capability(capability).await.unwrap_or(false)
    }

    /// Whether the daemon spawns `TerminalStartup::AgentLaunch`. An older daemon answers that
    /// startup with an untyped malformed-request error, so callers gate on this instead.
    pub async fn supports_agent_launch(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::AGENT_LAUNCH_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon spawns `TerminalStartup::SetupCommand`. An older daemon cannot decode
    /// that startup, so callers gate on this instead.
    pub async fn supports_setup_command(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::SETUP_COMMAND_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon honours `Attach { controlOnly: true }`.
    pub async fn supports_control_stream(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::CONTROL_STREAM_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Whether the daemon serves `CloseWorkspaceSessions`. An older daemon cannot end a removed
    /// project's sessions, so the remove dialog says they keep running.
    pub async fn supports_close_workspace_sessions(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::CLOSE_WORKSPACE_SESSIONS_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    pub async fn supports_terminal_continue(&self) -> bool {
        self.supports_capability(crate::daemon::protocol::TERMINAL_CONTINUE_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    /// Opens a cancellable paste on a local session and returns its id for `PasteWrite` chunks.
    /// Same local-control gate as `write_terminal`.
    pub async fn begin_paste(&self, session_id: &str) -> Result<String, IpcError> {
        self.require_local_control(session_id).await?;
        match self
            .send_local_control(DaemonRequest::BeginPaste {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::BeginPasteOk { paste_id } => Ok(paste_id),
            response => Err(write_response(response)
                .err()
                .unwrap_or_else(|| IpcError::internal("Unexpected paste registration reply"))),
        }
    }

    pub async fn write_paste_chunk(
        &self,
        session_id: &str,
        paste_id: &str,
        data: Vec<u8>,
        final_chunk: bool,
    ) -> Result<(), IpcError> {
        self.require_local_control(session_id).await?;
        let resp = self
            .send_local_control(DaemonRequest::PasteWrite {
                session_id: session_id.to_string(),
                paste_id: paste_id.to_string(),
                data,
                final_chunk,
            })
            .await?;
        write_response(resp)
    }

    /// Cancels the paste `paste_id` server-side: (found, bytes_written, settled).
    pub async fn cancel_paste(
        &self,
        session_id: &str,
        paste_id: &str,
    ) -> Result<(bool, u64, bool), IpcError> {
        match self
            .send_interactive_request(DaemonRequest::CancelPaste {
                session_id: session_id.to_string(),
                paste_id: paste_id.to_string(),
            })
            .await?
        {
            DaemonResponse::CancelPasteOk {
                found,
                bytes_written,
                settled,
            } => Ok((found, bytes_written, settled)),
            other => Err(write_response(other).err().unwrap_or_else(|| {
                IpcError::new(IpcErrorCode::InternalError, "Unexpected daemon response")
            })),
        }
    }

    pub async fn resize_terminal(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), IpcError> {
        // The native surface dispatcher is generation-less. Geometry is not payload
        // input: resolving the remote's CURRENT generation here is safe (the daemon
        // applies it under its live connection), unlike generation-less writes which
        // must be rejected for remote sessions.
        match self
            .send_interactive_request(DaemonRequest::RemoteSessionDetails {
                session_id: session_id.into(),
            })
            .await?
        {
            DaemonResponse::RemoteSessionDetailsOk {
                details: Some(details),
                ..
            } => {
                return crate::ipc::terminal::remote_control_result(
                    self.send_interactive_request(DaemonRequest::RemoteResize {
                        session_id: session_id.into(),
                        generation: details.generation,
                        cols,
                        rows,
                    })
                    .await?,
                );
            }
            DaemonResponse::RemoteSessionError { failure } => {
                return Err(IpcError::internal(failure.to_string()).with_details(
                    serde_json::to_value(failure)
                        .map_err(|error| IpcError::internal(error.to_string()))?,
                ));
            }
            DaemonResponse::Error { message, .. } => return Err(IpcError::internal(message)),
            _ => {}
        }
        let resp = self
            .send_local_control(DaemonRequest::Resize {
                session_id: session_id.to_string(),
                cols,
                rows,
            })
            .await?;

        match resp {
            DaemonResponse::ResizeOk => Ok(()),
            DaemonResponse::Error { message, code, .. } => Err(local_control_error(message, code)),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn signal_terminal(
        &self,
        session_id: &str,
        signal: TerminalSignal,
    ) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Signal {
                session_id: session_id.to_string(),
                signal,
            })
            .await?;

        match resp {
            DaemonResponse::SignalOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn close_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        if session_id.starts_with("daemon-session:") {
            // P12 (round 2): a failed descriptor lookup must not silently skip
            // the remote close — local close is then not proof that the remote
            // PTY terminated, so surface uncertainty instead of masking it.
            match self
                .paired_terminal_descriptor(session_id.to_string())
                .await
            {
                Ok(Some(descriptor)) => {
                    let cleanup_req_id = uuid::Uuid::new_v4().to_string();
                    let close_op = crate::paired_host::client::OperationRequest {
                        host_id: descriptor.host_id.clone(),
                        generation: descriptor.generation,
                        operation: crate::paired_host::client::Operation::CloseSession {
                            session_id: descriptor.target.session_id.clone(),
                            request: crate::remote::machine_protocol::CloseSessionRequest {
                                request_id: cleanup_req_id.clone(),
                                daemon_epoch: descriptor.target.daemon_epoch,
                            },
                        },
                    };
                    match self.paired_host_operation(close_op).await {
                        Ok(_) => {}
                        Err(ref e) if e.code == "SESSION_NOT_FOUND" => {}
                        Err(ref e)
                            if e.ambiguous
                                || matches!(
                                    e.code.as_str(),
                                    "TIMEOUT" | "OPERATION_OUTCOME_UNKNOWN"
                                ) =>
                        {
                            // P12: an ambiguous close is not a success. Poll the operation
                            // journal a bounded number of times for a definitive outcome;
                            // if it stays unknown, refuse to acknowledge local-only success.
                            let mut determined = false;
                            for _attempt in 0..5 {
                                let journal_req = crate::paired_host::client::OperationRequest {
                                    host_id: descriptor.host_id.clone(),
                                    generation: descriptor.generation,
                                    operation: crate::paired_host::client::Operation::Operation {
                                        request_id: cleanup_req_id.clone(),
                                    },
                                };
                                match self.paired_host_operation(journal_req).await {
                                Ok(op_resp) => if let crate::paired_host::client::OperationResult::Operation(
                                        crate::remote::machine_protocol::Operation::Completed { outcome, .. },
                                    ) = op_resp.result { match *outcome {
                                        crate::remote::machine_protocol::OperationOutcome::Error { error } => {
                                            return Err(IpcError::new(
                                                IpcErrorCode::Custom("REMOTE_CLOSE_FAILED".to_string()),
                                                format!("Remote session close failed: {}", error.message),
                                            ));
                                        }
                                        _ => {
                                            determined = true;
                                            break;
                                        }
                                    }
                                },
                                Err(journal_err) if journal_err.code == "SESSION_NOT_FOUND" => {
                                    // The paired host does not know the host/session at all:
                                    // the remote session is gone.
                                    determined = true;
                                    break;
                                }
                                // P12 (round 2): OPERATION_NOT_FOUND means the close
                                // request never committed remotely — i.e. the remote
                                // session may still be running. It is NOT proof of a
                                // closed session, so stay unresolved.
                                Err(_) => {}
                            }
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            if !determined {
                                return Err(IpcError::new(
                                IpcErrorCode::Custom("REMOTE_CLOSE_UNCERTAIN".to_string()),
                                "Remote paired-session close outcome is unknown; the session may still be running on the paired host",
                            )
                            .with_details(serde_json::json!({
                                "cleanupRequestId": cleanup_req_id,
                                "hostId": descriptor.host_id,
                                "generation": descriptor.generation,
                                "remoteSessionId": descriptor.target.session_id,
                                "remoteCloseUnknown": true,
                            })));
                            }
                        }
                        Err(e) => {
                            // P12: a definitive remote failure must not be masked by the
                            // local daemon close succeeding afterwards.
                            return Err(IpcError::new(
                                IpcErrorCode::Custom("REMOTE_CLOSE_FAILED".to_string()),
                                format!("Remote paired-session close failed: {}", e.code),
                            )
                            .with_details(serde_json::json!({
                                "hostId": descriptor.host_id,
                                "generation": descriptor.generation,
                                "remoteSessionId": descriptor.target.session_id,
                                "cause": e.code,
                            })));
                        }
                    }
                }
                Ok(None) => {}
                Err(descriptor_err) => {
                    return Err(IpcError::new(
                        IpcErrorCode::Custom("REMOTE_CLOSE_UNCERTAIN".to_string()),
                        format!(
                            "Paired descriptor lookup failed while closing; the remote session may still be running: {}",
                            descriptor_err.code
                        ),
                    )
                    .with_details(serde_json::json!({
                        "sessionId": session_id,
                        "cause": descriptor_err.code,
                        "remoteCloseUnknown": true,
                    })));
                }
            }
        }

        self.remove_remote_connection_for_session(session_id);
        self.remove_local_connection_for_session(session_id);

        let resp = self
            .send_request(DaemonRequest::Close {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::CloseOk => Ok(()),
            DaemonResponse::Error {
                message,
                code,
                details,
            } => {
                if code.as_deref() == Some("SESSION_NOT_FOUND") {
                    let det = details.unwrap_or_else(|| {
                        serde_json::json!({
                            "source": "daemon_close",
                            "kind": "session_not_found",
                            "sessionId": session_id,
                        })
                    });
                    Err(IpcError::new(IpcErrorCode::SessionNotFound, message).with_details(det))
                } else if let Some(ref c) = code {
                    let ipc_code = IpcErrorCode::from_code_str(c);
                    let mut err = IpcError::new(ipc_code, message);
                    if let Some(d) = details {
                        err = err.with_details(d);
                    }
                    Err(err)
                } else {
                    Err(IpcError::new(IpcErrorCode::InternalError, message))
                }
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn detach_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        self.remove_remote_connection_for_session(session_id);
        self.remove_local_connection_for_session(session_id);
        if !session_id.starts_with("daemon-session:") {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "Detach is supported only for paired sessions",
            ));
        }
        self.paired_terminal_detach(session_id.to_string())
            .await
            .map_err(|e| IpcError::new(IpcErrorCode::InternalError, e.code))
    }

    pub async fn hibernate_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Hibernate {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::HibernateOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn suspend_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Suspend {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::SuspendOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn resume_terminal(&self, session_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::Resume {
                session_id: session_id.to_string(),
            })
            .await?;

        match resp {
            DaemonResponse::ResumeOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Live identity of every session (read-only; never collapses an error to an empty list).
    pub async fn describe_live_sessions(
        &self,
    ) -> Result<Vec<crate::daemon::protocol::LiveSessionInfo>, IpcError> {
        match self
            .send_request(DaemonRequest::DescribeLiveSessions)
            .await?
        {
            DaemonResponse::DescribeLiveSessionsOk { sessions, .. } => Ok(sessions),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn list_session_summaries(
        &self,
    ) -> Result<Option<Vec<SessionSummaryEntry>>, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(LIST_SESSION_SUMMARIES_CAPABILITY) {
            *slot = Some(conn);
            return Ok(None);
        }
        let request = DaemonRequest::ListSessionSummaries;
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(LIST_SESSION_SUMMARIES_CAPABILITY) {
                    *slot = Some(conn);
                    return Ok(None);
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::ListSessionSummariesOk { epoch, sessions } => {
                *self.epoch.write() = Some(epoch);
                Ok(Some(sessions))
            }
            DaemonResponse::Error { message, .. } => Err(IpcError::internal(message)),
            _ => Err(IpcError::internal(
                "Unexpected daemon session summaries response",
            )),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<String>, IpcError> {
        let resp = self.send_request(DaemonRequest::ListSessions).await?;

        match resp {
            DaemonResponse::ListSessionsOk { epoch, sessions } => {
                *self.epoch.write() = Some(epoch);
                Ok(sessions)
            }
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// This daemon's direct-path telemetry. An older daemon answers an untyped error, reported
    /// as `DaemonUpgradeRequired` so callers can tell it from a failure.
    pub async fn direct_path_status(
        &self,
    ) -> Result<crate::paired_host::direct_metrics::DirectPathStatusResponse, IpcError> {
        match self.send_request(DaemonRequest::DirectPathStatus).await? {
            DaemonResponse::DirectPathStatusOk { status } => Ok(status),
            DaemonResponse::Error {
                code: None,
                message,
                ..
            } => Err(IpcError::new(IpcErrorCode::DaemonUpgradeRequired, message)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn resource_usage(
        &self,
    ) -> Result<crate::daemon::resource_usage::HostResourceSnapshot, IpcError> {
        match self.send_request(DaemonRequest::ResourceUsage).await? {
            DaemonResponse::ResourceUsageOk { snapshot } => Ok(snapshot),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn permissions_status(
        &self,
    ) -> Result<Option<crate::permissions::DaemonPermissionsSnapshot>, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
            *slot = Some(conn);
            return Ok(None);
        }
        let request = DaemonRequest::PermissionsStatus;
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
                    *slot = Some(conn);
                    return Ok(None);
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::PermissionsStatusOk { snapshot } => Ok(Some(snapshot)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn request_permission(&self, target: &str) -> Result<Option<bool>, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
            *slot = Some(conn);
            return Ok(None);
        }
        let request = DaemonRequest::RequestPermission {
            target: target.to_string(),
        };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::DAEMON_PERMISSIONS_CAPABILITY) {
                    *slot = Some(conn);
                    return Ok(None);
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::RequestPermissionOk { granted } => Ok(Some(granted)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn resource_processes(
        &self,
        session_id: Option<String>,
    ) -> Result<crate::daemon::resource_usage::ProcessListSnapshot, IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support process inspection; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::ResourceProcesses { session_id };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(_) if from_cache => {
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support process inspection; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, false))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, false)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::ResourceProcessesOk { snapshot } => Ok(snapshot),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    pub async fn kill_process(&self, pid: u32, started_at: Option<u64>) -> Result<(), IpcError> {
        let mut slot = self.connection.lock().await;
        let cached = slot.take();
        let from_cache = cached.is_some();
        let mut conn = match cached {
            Some(conn) => conn,
            None => self.connect_and_handshake().await?,
        };
        if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
            *slot = Some(conn);
            return Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "Running background service does not support process termination; restart Ferryx to upgrade.",
            ));
        }
        let request = DaemonRequest::KillProcess { pid, started_at };
        let response = match conn.request(&request).await {
            Ok(response) => response,
            Err(error) if from_cache && !error.may_have_been_delivered => {
                // Connection broke before writing the request (e.g. idle socket closed after
                // daemon restart); safe to reconnect and send once.
                drop(conn);
                conn = self.connect_and_handshake().await?;
                if !conn.has_capability(crate::daemon::protocol::RESOURCE_PROCESSES_CAPABILITY) {
                    *slot = Some(conn);
                    return Err(IpcError::new(
                        IpcErrorCode::DaemonUpgradeRequired,
                        "Running background service does not support process termination; restart Ferryx to upgrade.",
                    ));
                }
                conn.request(&request)
                    .await
                    .map_err(|error| error.into_ipc_error(&request, true))?
            }
            Err(error) => return Err(error.into_ipc_error(&request, true)),
        };
        *slot = Some(conn);
        match response {
            DaemonResponse::KillProcessOk => Ok(()),
            DaemonResponse::Error {
                code,
                message,
                details,
            } => {
                let mut err = IpcError::new(
                    code.as_deref()
                        .map(IpcErrorCode::from_code_str)
                        .unwrap_or(IpcErrorCode::InternalError),
                    message,
                );
                if let Some(details) = details {
                    err = err.with_details(details);
                }
                Err(err)
            }
            _ => Err(IpcError::internal("Unexpected daemon response")),
        }
    }

    /// The prompt an agent pane is asking now, or `None` when its screen holds none.
    pub async fn agent_prompt_get(
        &self,
        session_id: String,
        registry_id: Option<String>,
    ) -> Result<Option<crate::daemon::protocol::AgentPromptView>, IpcError> {
        match self
            .send_request(DaemonRequest::AgentPromptGet {
                session_id,
                registry_id,
            })
            .await?
        {
            DaemonResponse::AgentPromptGetOk { prompt } => Ok(prompt),
            other => Err(agent_prompt_failure(other)),
        }
    }

    /// Answer the prompt `agent_prompt_get` returned. Never retried: an answer may have typed keys.
    pub async fn agent_prompt_answer(
        &self,
        session_id: String,
        prompt_id: String,
        screen_revision: String,
        answer: crate::daemon::protocol::AgentPromptAnswerInput,
        registry_id: Option<String>,
    ) -> Result<crate::scoped_contracts::DeliveryReceipt, IpcError> {
        let request = DaemonRequest::AgentPromptAnswer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            registry_id,
        };
        match self.send_request(request).await? {
            DaemonResponse::AgentPromptAnswerOk { receipt } => Ok(receipt),
            other => Err(agent_prompt_failure(other)),
        }
    }

    /// Resolves an ambiguous prompt, but only against a daemon that advertises
    /// `agentPromptResolveAmbiguousV1`. A predecessor already advertises `agentPromptV1`, so
    /// that older name does not imply this request decodes: the capability is negotiated on
    /// the connection that would write it, and a peer without it receives no frame at all.
    ///
    /// A missing capability is refused as [`IpcErrorCode::UnsupportedCapability`], so the
    /// caller learns the peer is older instead of getting a decode error from it. Nothing is
    /// retried on another peer: the daemon that refused the name is the daemon this client
    /// talks to, and a retry elsewhere could type into a different machine's pane.
    pub async fn agent_prompt_resolve_ambiguous(
        &self,
        session_id: String,
        prompt_id: String,
        screen_revision: String,
    ) -> Result<(), IpcError> {
        let Some(response) = self
            .negotiated_optional_request(
                crate::daemon::protocol::AGENT_PROMPT_RESOLVE_AMBIGUOUS_CAPABILITY,
                DaemonRequest::AgentPromptResolveAmbiguous {
                    session_id,
                    prompt_id,
                    screen_revision,
                },
            )
            .await?
        else {
            return Err(IpcError::unsupported_capability(
                "The running Ferryx daemon predates resolving an ambiguous agent prompt; it works after the daemon restarts",
            ));
        };
        match response {
            DaemonResponse::AgentPromptResolveAmbiguousOk => Ok(()),
            other => Err(agent_prompt_failure(other)),
        }
    }

    /// Sends a pane-chat forward (`ReferenceChatFile`) exactly as [`Self::send_request_one_shot`]
    /// does, but only to a daemon that advertises `paneChatForwardV1`.
    ///
    /// A daemon older than this GUI cannot decode the request and would answer with a raw
    /// `Malformed request: unknown variant`. It receives no frame; the caller gets
    /// [`local_daemon_too_old_for_chat`] instead. The daemon is never restarted for this: it
    /// owns every PTY, and it serves the forward once it is updated in its own time.
    pub async fn send_pane_chat_forward(
        &self,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, IpcError> {
        let capability = crate::daemon::protocol::PANE_CHAT_FORWARD_CAPABILITY;
        if !self.supports_capability(capability).await? {
            return Err(local_daemon_too_old_for_chat());
        }
        self.send_request_one_shot(request).await
    }

    pub async fn ping(&self) -> Result<(), IpcError> {
        let resp = self.send_request(DaemonRequest::Ping).await?;
        match resp {
            DaemonResponse::Pong => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_get_status(&self) -> Result<DaemonRemoteStatus, IpcError> {
        let resp = self.send_request(DaemonRequest::RemoteGetStatus).await?;
        match resp {
            DaemonResponse::RemoteStatusOk { status } => Ok(status),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_configure(&self, config: RemoteGatewayConfig) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteConfigure { config })
            .await?;
        match resp {
            DaemonResponse::RemoteConfigureOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_create_pairing_code(
        &self,
        permission: Option<DevicePermission>,
    ) -> Result<String, IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteCreatePairingCode { permission })
            .await?;
        match resp {
            DaemonResponse::RemotePairingCodeOk { code, .. } => Ok(code),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_create_pairing_code_detailed(
        &self,
        permission: Option<DevicePermission>,
    ) -> Result<(String, Option<String>, Option<String>, Option<String>), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteCreatePairingCode { permission })
            .await?;
        match resp {
            DaemonResponse::RemotePairingCodeOk {
                code,
                pairing_token,
                machine_id,
                relay_url,
            } => Ok((code, pairing_token, machine_id, relay_url)),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_list_devices(&self) -> Result<Vec<DeviceInfo>, IpcError> {
        let resp = self.send_request(DaemonRequest::RemoteListDevices).await?;
        match resp {
            DaemonResponse::RemoteListDevicesOk { devices } => Ok(devices),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Owner role change. Never retried: the daemon's answer is the only record of the outcome.
    pub async fn remote_set_device_permission(
        &self,
        device_id: &str,
        permission: DevicePermission,
    ) -> Result<DeviceInfo, IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteSetDevicePermission {
                device_id: device_id.to_string(),
                permission,
            })
            .await?;
        match resp {
            DaemonResponse::RemoteSetDevicePermissionOk { device } => Ok(device),
            DaemonResponse::Error { message, code: Some(code), .. } => {
                Err(IpcError::new(IpcErrorCode::from_code_str(&code), message))
            }
            DaemonResponse::Error { .. } => Err(IpcError::new(
                IpcErrorCode::DaemonUpgradeRequired,
                "The running Ferryx daemon predates device role changes; they work after the daemon restarts",
            )),
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_revoke_device(&self, device_id: &str) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteRevokeDevice {
                device_id: device_id.to_string(),
            })
            .await?;
        match resp {
            DaemonResponse::RemoteRevokeDeviceOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_set_active_selection(
        &self,
        selection: Option<RemoteActiveDesktopSelection>,
    ) -> Result<(), IpcError> {
        self.remote_set_active_selection_with_ssh_store(selection, None)
            .await
    }

    pub async fn remote_set_active_selection_with_ssh_store(
        &self,
        selection: Option<RemoteActiveDesktopSelection>,
        ssh_store_path: Option<PathBuf>,
    ) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteSetActiveSelection {
                selection,
                ssh_store_path,
            })
            .await?;
        match resp {
            DaemonResponse::RemoteSetActiveSelectionOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    /// Tells the daemon whether a desktop viewer is currently displaying `session_id` so
    /// hidden remote SSH sessions can be throttled to background priority/coalescing.
    pub async fn set_session_visibility(
        &self,
        session_id: &str,
        visible: bool,
    ) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::SetSessionVisibility {
                session_id: session_id.to_owned(),
                visible,
            })
            .await?;
        match resp {
            DaemonResponse::SetSessionVisibilityOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn session_mute(&self, session_ref: &str, muted: bool) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::SessionMute {
                session_ref: session_ref.to_string(),
                muted,
            })
            .await?;
        match resp {
            DaemonResponse::SessionMuteOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::DaemonUpgradeRequired, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_set_window_focused(&self, focused: bool) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteSetWindowFocused { focused })
            .await?;
        match resp {
            DaemonResponse::RemoteSetWindowFocusedOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::DaemonUpgradeRequired, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn remote_get_active_selection(
        &self,
    ) -> Result<Option<RemoteActiveDesktopSelection>, IpcError> {
        let resp = self
            .send_request(DaemonRequest::RemoteGetActiveSelection)
            .await?;
        match resp {
            DaemonResponse::RemoteGetActiveSelectionOk { selection } => Ok(selection),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn save_session(&self, session: PersistedWorkspaceSession) -> Result<(), IpcError> {
        let resp = self
            .send_request(DaemonRequest::SaveSession { session })
            .await?;

        match resp {
            DaemonResponse::SaveSessionOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn load_session(&self) -> Result<Option<PersistedWorkspaceSession>, IpcError> {
        let resp = self.send_request(DaemonRequest::LoadSession).await?;

        match resp {
            DaemonResponse::LoadSessionOk { session } => Ok(session),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }

    pub async fn clear_session(&self) -> Result<(), IpcError> {
        let resp = self.send_request(DaemonRequest::ClearSession).await?;

        match resp {
            DaemonResponse::ClearSessionOk => Ok(()),
            DaemonResponse::Error { message, .. } => {
                Err(IpcError::new(IpcErrorCode::InternalError, message))
            }
            _ => Err(IpcError::new(
                IpcErrorCode::InternalError,
                "Unexpected daemon response",
            )),
        }
    }
}

#[cfg(all(test, unix))]
#[path = "client_handover_tests.rs"]
mod client_handover_tests;

#[cfg(test)]
mod close_workspace_sessions_tests {
    use super::*;

    fn code_less(message: &str) -> DaemonResponse {
        DaemonResponse::Error {
            message: message.into(),
            code: None,
            details: None,
        }
    }

    #[test]
    fn an_older_daemon_reports_upgrade_required_and_a_failure_stays_internal() {
        assert!(
            close_workspace_sessions_reply(DaemonResponse::CloseWorkspaceSessionsOk, true).is_ok()
        );
        let older = close_workspace_sessions_reply(
            code_less("Malformed request: unknown variant `closeWorkspaceSessions`"),
            false,
        )
        .unwrap_err();
        assert_eq!(older.code, IpcErrorCode::DaemonUpgradeRequired);
        let failed = close_workspace_sessions_reply(
            DaemonResponse::Error {
                message: "failed to close session".into(),
                code: Some(crate::daemon::protocol::CLOSE_WORKSPACE_SESSIONS_FAILED.into()),
                details: None,
            },
            true,
        )
        .unwrap_err();
        assert_eq!(failed.code, IpcErrorCode::InternalError);
    }

    #[test]
    fn a_code_less_error_from_a_daemon_that_advertises_the_capability_stays_internal() {
        let failed =
            close_workspace_sessions_reply(code_less("daemon is shutting down"), true).unwrap_err();
        assert_eq!(failed.code, IpcErrorCode::InternalError);
        assert_eq!(failed.message, "daemon is shutting down");
    }

    #[test]
    fn a_catalog_error_is_upgrade_required_only_without_the_capability() {
        let older = close_workspace_sessions_capability_error("Malformed request".into(), false);
        assert_eq!(older.code, IpcErrorCode::DaemonUpgradeRequired);
        let failed = close_workspace_sessions_capability_error("catalog unreadable".into(), true);
        assert_eq!(failed.code, IpcErrorCode::InternalError);
    }
}

#[cfg(test)]
mod local_control_isolation_tests {
    use super::*;

    #[cfg(unix)]
    fn stream_pair() -> (DaemonStream, DaemonStream) {
        tokio::net::UnixStream::pair().unwrap()
    }

    #[cfg(not(unix))]
    async fn stream_pair() -> (DaemonStream, DaemonStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap());
        let (client, accepted) = tokio::join!(client, listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    #[tokio::test]
    async fn paste_connection_does_not_block_keys_on_same_session() {
        let client = DaemonClient::new();
        let paste = client.paste_client();
        assert!(!Arc::ptr_eq(
            &client.remote_connections,
            &paste.remote_connections
        ));
        assert!(Arc::ptr_eq(&client.epoch, &paste.epoch));
        assert!(Arc::ptr_eq(
            &client.upgrade_requested,
            &paste.upgrade_requested
        ));
        let session_id = "paste-and-key";

        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;
        let (reader, writer) = client_stream.into_split();
        let key_slot = client.local_connection_for_session(session_id).unwrap();
        *key_slot.connection.lock().await = Some(ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(reader),
            writer,
        });
        let paste_slot = paste.local_connection_for_session(session_id).unwrap();
        let held_paste = paste_slot.connection.lock().await;
        let server = tokio::spawn(async move {
            let (reader, mut writer) = server_stream.into_split();
            let mut reader = BufReader::new(reader);
            for index in 0..2 {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let response = match (index, serde_json::from_str::<DaemonRequest>(&line).unwrap())
                {
                    (0, DaemonRequest::RemoteSessionDetails { session_id: id }) => {
                        assert_eq!(id, session_id);
                        DaemonResponse::RemoteSessionDetailsOk {
                            details: None,
                            legacy_direct_ssh: false,
                            paired: None,
                        }
                    }
                    (
                        1,
                        DaemonRequest::Write {
                            session_id: id,
                            data,
                        },
                    ) => {
                        assert_eq!(id, session_id);
                        assert_eq!(data, [3]);
                        DaemonResponse::WriteOk
                    }
                    (_, request) => panic!("unexpected request: {request:?}"),
                };
                writer
                    .write_all(
                        format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.write_terminal(session_id, vec![3]),
        )
        .await;
        drop(held_paste);
        if !matches!(&result, Ok(Ok(()))) {
            server.abort();
        }
        assert!(
            matches!(result, Ok(Ok(()))),
            "key waited on paste connection: {result:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn paste_cancel_uses_control_connection_while_paste_connection_is_held() {
        let client = DaemonClient::new();
        let paste = client.paste_client();
        let session_id = "cancel-paste-wire";
        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;
        let (reader, writer) = client_stream.into_split();
        let key_slot = client.local_connection_for_session(session_id).unwrap();
        *key_slot.connection.lock().await = Some(ActiveConnection {
            capabilities: Vec::new(),
            reader: BufReader::new(reader),
            writer,
        });
        let paste_slot = paste.local_connection_for_session(session_id).unwrap();
        let held = paste_slot.connection.lock().await;
        let server = tokio::spawn(async move {
            let (reader, mut writer) = server_stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            assert!(
                matches!(serde_json::from_str::<DaemonRequest>(&line).unwrap(),
                DaemonRequest::CancelPaste { session_id: id, paste_id } if id == session_id && paste_id == "registered")
            );
            let response = DaemonResponse::CancelPasteOk {
                found: true,
                bytes_written: 11776,
                settled: true,
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes())
                .await
                .unwrap();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.cancel_paste(session_id, "registered"),
        )
        .await;
        drop(held);
        if !matches!(&result, Ok(Ok(_))) {
            server.abort();
        }
        assert_eq!(result.unwrap().unwrap(), (true, 11776, true));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn public_local_control_bypasses_busy_general_and_shared_interactive_connections() {
        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;

        let client = DaemonClient::new();
        let session_id = "isolated-public-local-control";
        let (reader, writer) = client_stream.into_split();
        client.local_connections.lock().insert(
            session_id.into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );

        // Hold BOTH the general connection lock AND the shared interactive_connection lock.
        // Public local write and resize MUST finish over the session-dedicated slot without waiting on either.
        let general_guard = client.connection.lock().await;
        let interactive_guard = client.interactive_connection.lock().await;

        let server = tokio::spawn(async move {
            let (reader, mut writer) = server_stream.into_split();
            let mut reader = BufReader::new(reader);
            for index in 0..4 {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let request: DaemonRequest = serde_json::from_str(&line).unwrap();
                let response = match (index, request) {
                    (0 | 2, DaemonRequest::RemoteSessionDetails { session_id: id }) => {
                        assert_eq!(id, session_id);
                        DaemonResponse::RemoteSessionDetailsOk {
                            details: None,
                            legacy_direct_ssh: false,
                            paired: None,
                        }
                    }
                    (
                        1,
                        DaemonRequest::Write {
                            session_id: id,
                            data,
                        },
                    ) => {
                        assert_eq!(id, session_id);
                        assert_eq!(data, b"x");
                        DaemonResponse::WriteOk
                    }
                    (
                        3,
                        DaemonRequest::Resize {
                            session_id: id,
                            cols,
                            rows,
                        },
                    ) => {
                        assert_eq!(id, session_id);
                        assert_eq!((cols, rows), (100, 30));
                        DaemonResponse::ResizeOk
                    }
                    (_, request) => panic!("unexpected request: {request:?}"),
                };
                writer
                    .write_all(
                        format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let result = tokio::time::timeout(Duration::from_secs(2), async {
            client
                .write_terminal_at_generation(session_id, None, b"x".to_vec())
                .await?;
            client
                .resize_terminal_at_generation(session_id, None, 100, 30)
                .await
        })
        .await;

        drop(interactive_guard);
        drop(general_guard);

        if result.is_err() {
            server.abort();
        }
        result
            .expect("local control waited on general or shared interactive connection")
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn local_write_preserves_partial_delivery_error_details() {
        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;
        let client = DaemonClient::new();
        let (reader, writer) = client_stream.into_split();
        client.local_connections.lock().insert(
            "partial-write".into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );
        let details =
            serde_json::json!({ "inputWritten": true, "bytesWritten": 3, "partial": true });
        let expected = details.clone();
        let server = tokio::spawn(async move {
            let (reader, mut writer) = server_stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(&line).unwrap(),
                DaemonRequest::RemoteSessionDetails { .. }
            ));
            let response = DaemonResponse::RemoteSessionDetailsOk {
                details: None,
                legacy_direct_ssh: false,
                paired: None,
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes())
                .await
                .unwrap();
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            assert!(
                matches!(serde_json::from_str::<DaemonRequest>(&line).unwrap(),
                DaemonRequest::Write { data, .. } if data == b"abcdef")
            );
            let response = DaemonResponse::Error {
                code: Some("PTY_IO_ERROR".into()),
                message: "input stalled".into(),
                details: Some(details),
            };
            writer
                .write_all(format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes())
                .await
                .unwrap();
            line.clear();
            assert_eq!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "partial write must not be retried"
            );
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.write_terminal("partial-write", b"abcdef".to_vec()),
        )
        .await;
        drop(client);
        let served = tokio::time::timeout(Duration::from_secs(5), server).await;
        served.expect("fixture connection closes").unwrap();
        let error = result.expect("write response arrives").unwrap_err();
        assert_eq!(error.code, IpcErrorCode::PtyIoError);
        assert_eq!(error.details, Some(expected));
    }

    #[tokio::test]
    async fn two_session_contention_session_b_proceeds_while_session_a_classification_withheld() {
        #[cfg(unix)]
        let (client_a, server_a) = stream_pair();
        #[cfg(not(unix))]
        let (client_a, server_a) = stream_pair().await;

        #[cfg(unix)]
        let (client_b, server_b) = stream_pair();
        #[cfg(not(unix))]
        let (client_b, server_b) = stream_pair().await;

        let client = DaemonClient::new();
        let session_a = "session-a-withheld";
        let session_b = "session-b-unblocked";

        let (reader_a, writer_a) = client_a.into_split();
        client.local_connections.lock().insert(
            session_a.into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader_a),
                    writer: writer_a,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );

        let (reader_b, writer_b) = client_b.into_split();
        client.local_connections.lock().insert(
            session_b.into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader_b),
                    writer: writer_b,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );

        let (a_entered_tx, a_entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (a_release_tx, a_release_rx) = tokio::sync::oneshot::channel::<()>();

        let server_a_task = tokio::spawn(async move {
            let (reader, mut writer) = server_a.into_split();
            let mut reader = BufReader::new(reader);

            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let req: DaemonRequest = serde_json::from_str(&line).unwrap();
            match req {
                DaemonRequest::RemoteSessionDetails { session_id } => {
                    assert_eq!(session_id, session_a);
                }
                other => panic!("expected RemoteSessionDetails for session A, got: {other:?}"),
            }

            let _ = a_entered_tx.send(());
            let _ = a_release_rx.await;

            let details_resp = DaemonResponse::RemoteSessionDetailsOk {
                details: None,
                legacy_direct_ssh: false,
                paired: None,
            };
            writer
                .write_all(
                    format!("{}\n", serde_json::to_string(&details_resp).unwrap()).as_bytes(),
                )
                .await
                .unwrap();

            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let write_req: DaemonRequest = serde_json::from_str(&line).unwrap();
            match write_req {
                DaemonRequest::Write { session_id, data } => {
                    assert_eq!(session_id, session_a);
                    assert_eq!(data, b"bytes-a");
                }
                other => panic!("expected Write for session A, got: {other:?}"),
            }

            let write_resp = DaemonResponse::WriteOk;
            writer
                .write_all(format!("{}\n", serde_json::to_string(&write_resp).unwrap()).as_bytes())
                .await
                .unwrap();

            // Assert exactly-once delivery: no further requests, client closes connection
            line.clear();
            assert_eq!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "server A observed unexpected extra request"
            );
        });

        let server_b_task = tokio::spawn(async move {
            let (reader, mut writer) = server_b.into_split();
            let mut reader = BufReader::new(reader);

            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let req: DaemonRequest = serde_json::from_str(&line).unwrap();
            match req {
                DaemonRequest::RemoteSessionDetails { session_id } => {
                    assert_eq!(session_id, session_b);
                }
                other => panic!("expected RemoteSessionDetails for session B, got: {other:?}"),
            }
            let details_resp = DaemonResponse::RemoteSessionDetailsOk {
                details: None,
                legacy_direct_ssh: false,
                paired: None,
            };
            writer
                .write_all(
                    format!("{}\n", serde_json::to_string(&details_resp).unwrap()).as_bytes(),
                )
                .await
                .unwrap();

            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let write_req: DaemonRequest = serde_json::from_str(&line).unwrap();
            match write_req {
                DaemonRequest::Write { session_id, data } => {
                    assert_eq!(session_id, session_b);
                    assert_eq!(data, b"bytes-b");
                }
                other => panic!("expected Write for session B, got: {other:?}"),
            }
            let write_resp = DaemonResponse::WriteOk;
            writer
                .write_all(format!("{}\n", serde_json::to_string(&write_resp).unwrap()).as_bytes())
                .await
                .unwrap();

            // Assert exactly-once delivery: no further requests, client closes connection
            line.clear();
            assert_eq!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "server B observed unexpected extra request"
            );
        });

        let client_a = client.clone();
        let client_b = client.clone();

        let a_task = tokio::spawn(async move {
            client_a
                .write_terminal_at_generation(session_a, None, b"bytes-a".to_vec())
                .await
        });

        if let Err(e) = tokio::time::timeout(Duration::from_secs(2), a_entered_rx).await {
            let _ = a_release_tx.send(());
            a_task.abort();
            server_a_task.abort();
            server_b_task.abort();
            panic!("session A classification timed out before reaching server: {e}");
        }

        let b_result = tokio::time::timeout(Duration::from_secs(2), async {
            client_b
                .write_terminal_at_generation(session_b, None, b"bytes-b".to_vec())
                .await
        })
        .await;

        if let Err(e) = &b_result {
            let _ = a_release_tx.send(());
            a_task.abort();
            server_a_task.abort();
            server_b_task.abort();
            panic!("session B local write blocked on session A: {e}");
        }
        b_result.unwrap().expect("session B write returned error");

        // Now release session A and ensure its write completes
        let _ = a_release_tx.send(());

        let a_result = tokio::time::timeout(Duration::from_secs(2), a_task).await;
        if let Err(e) = &a_result {
            server_a_task.abort();
            server_b_task.abort();
            panic!("session A timed out after release: {e}");
        }
        a_result
            .unwrap()
            .unwrap()
            .expect("session A write returned error");

        // Drop client slots to close write halves so server tasks see EOF for exactly-once check
        client.local_connections.lock().clear();

        server_a_task.await.unwrap();
        server_b_task.await.unwrap();
    }

    #[tokio::test]
    async fn remote_generation_fence_rejects_unversioned_write_and_preserves_local_slot() {
        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;

        let client = DaemonClient::new();
        let session_id = "remote-session-fenced";
        let (reader, writer) = client_stream.into_split();
        client.local_connections.lock().insert(
            session_id.into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );

        let server = tokio::spawn(async move {
            let (reader, mut writer) = server_stream.into_split();
            let mut reader = BufReader::new(reader);

            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let request: DaemonRequest = serde_json::from_str(&line).unwrap();
            match request {
                DaemonRequest::RemoteSessionDetails { session_id: id } => {
                    assert_eq!(id, session_id);
                    let details = crate::terminal::remote::RemoteSessionDetails {
                        descriptor: crate::terminal::remote::RemoteSessionDescriptor {
                            backend_session_id: id.to_string(),
                            target: crate::scoped_contracts::TargetRef {
                                host_id: "test-host".to_string(),
                                owner_id: "test-owner".to_string(),
                                epoch: crate::scoped_contracts::Epoch(42),
                                backend_session_id: "remote-target-id".to_string(),
                            },
                            config: crate::terminal::remote::RemoteSessionConfig {
                                host: crate::ssh::SshHost {
                                    os: None,
                                    id: "test-host".to_string(),
                                    label: "test-host".to_string(),
                                    hostname: "127.0.0.1".to_string(),
                                    username: None,
                                    port: None,
                                    identity_file: None,
                                    jump_host: None,
                                    source: crate::ssh::SshHostSource::Config,
                                    auth_method: crate::ssh::SshAuthMethod::Agent,
                                    disabled: None,
                                    shell: None,
                                },
                                environment: crate::ssh::runtime::RemoteEnvironment {
                                    os: None,
                                    platform: crate::ssh::runtime::RemotePlatform::Posix,
                                    executor: crate::ssh::runtime::RemoteExecutor::Sh,
                                    version: "test".to_string(),
                                    home: "/home".to_string(),
                                    temp: "/tmp".to_string(),
                                    git: true,
                                },
                                helper: crate::ssh::helper_setup::HelperLocation {
                                    executable: "/bin/helper".to_string(),
                                    root: "/tmp".to_string(),
                                },
                                project_id: "proj".to_string(),
                                project_path: "/proj".to_string(),
                                worktree: None,
                                agent_identity: None,
                            },
                            client_request_id: "req-123".to_string(),
                            remote_cursor: crate::ssh::bridge::RemoteCursor(0),
                            cols: 100,
                            rows: 30,
                        },
                        state: crate::terminal::remote::RemoteConnectionState::Connected,
                        generation: 42,
                        attempts: 0,
                        failure: None,
                        replay_gap: None,
                        pid: None,
                    };
                    let resp = DaemonResponse::RemoteSessionDetailsOk {
                        details: Some(Box::new(details)),
                        legacy_direct_ssh: false,
                        paired: None,
                    };
                    writer
                        .write_all(
                            format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                        )
                        .await
                        .unwrap();
                }
                other => panic!("expected RemoteSessionDetails, got {other:?}"),
            }

            line.clear();
            assert_eq!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "server observed mutating write after classification rejected"
            );
        });

        let write_result = tokio::time::timeout(
            Duration::from_secs(2),
            client.write_terminal_at_generation(session_id, None, b"unversioned-payload".to_vec()),
        )
        .await;

        client.local_connections.lock().clear();

        if let Err(e) = &write_result {
            server.abort();
            panic!("generation fence write timed out: {e}");
        }

        let err = write_result
            .unwrap()
            .expect_err("generation-less write on remote session must be rejected");

        assert_eq!(err.code, IpcErrorCode::InternalError);
        let details = err.details.expect("details object");
        assert_eq!(details["kind"], "staleGeneration");
        assert_eq!(details["inputWritten"], false);

        server.await.unwrap();
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn ssh_tunnel_capability_absent_on_windows() {
        use crate::daemon::protocol::SSH_TUNNEL_CAPABILITY;
        use crate::daemon::server::{capability_vector, Target};
        for local in [true, false] {
            assert!(!capability_vector(local, Target::current()).contains(&SSH_TUNNEL_CAPABILITY));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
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
            for prior in ["machinePairingV1", "sshPasswordV1", "dagStreamingV1"] {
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
            tunnel_capability_exchange(Arc::clone(&server), false, tunnel_handshake_requests())
                .await;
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
            tunnel_capability_exchange(Arc::clone(&server), false, tunnel_handshake_requests())
                .await;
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
                    crate::agent_control::delivery::TURN_START_MAX_MS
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
    fn a_supervisor_setup_run_outlasts_the_import_turn_and_runtime_download_and_status_keeps_fifteen_seconds(
    ) {
        use crate::daemon::protocol::SupervisorSetupAction;
        let run = DaemonRequest::SupervisorSetup {
            request: SupervisorSetupAction::Run {
                import_memory: true,
                projects: Vec::new(),
            },
            supervisor_id: None,
        };
        assert_eq!(request_timeout(&run), std::time::Duration::from_secs(1200));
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
            std::time::Duration::from_secs(1200)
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
        use crate::agent_control::AgentControlOp;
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

        // A live listener this client may not connect to belongs to an owner it cannot reach.
        std::fs::remove_file(&socket).unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreachable = client.existing_only_absence().await;
        assert_eq!(unreachable.code, IpcErrorCode::HostUnavailable);
        assert_eq!(unreachable.message, EXISTING_ONLY_UNREACHABLE_MESSAGE);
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
                failure: crate::terminal::remote::RemoteFailure {
                    kind: crate::terminal::remote::RemoteFailureKind::Disconnected,
                    message: "offline".into(),
                },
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
    #[cfg(feature = "native-terminal")]
    async fn ssh_reconnect_safety_desktop_encoded_input_retains_generation_and_typed_failure() {
        use crate::ipc::native_terminal::{
            encode_attached_native_input, encode_attached_native_mouse,
            encode_attached_native_paste,
        };
        use crate::native_terminal::surface_host::NativeTerminalSurfaceHostState;
        use crate::native_terminal::{MouseEvent, NativeTerminalInput};
        let state = NativeTerminalSurfaceHostState::default();
        let (_tx, rx) = mpsc::channel(4);
        state
            .attach_daemon_attachment::<tauri::test::MockRuntime>(
                "remote",
                DaemonAttachment {
                    session_id: "remote".into(),
                    epoch: 1,
                    start_sequence: None,
                    end_sequence: None,
                    gap: None,
                    history: bytes::Bytes::from_static(b"\x1b[?1000h\x1b[?1006h"),
                    history_segments: vec![],
                    pty_cols: Some(80),
                    pty_rows: Some(24),
                    remote_generation: None,
                    vt_query_ownership: crate::daemon::protocol::VtQueryOwnership::Client,
                    messages: rx,
                    stream_task: tokio::spawn(std::future::pending()),
                },
                None,
            )
            .unwrap();
        let key = serde_json::from_value::<NativeTerminalInput>(serde_json::json!({"keyEvent":{
            "key":"Enter","action":"Press","modifiers":{"shift":false,"ctrl":false,"alt":false,"superKey":false,"capsLock":false,"numLock":false},"utf8":null
        }})).unwrap();
        let mouse: MouseEvent = serde_json::from_value(serde_json::json!({
            "action":"Press","button":"Right","position":{"x":10.0,"y":10.0},
            "size":{"screenWidth":800,"screenHeight":480,"cellWidth":10,"cellHeight":20,"paddingTop":0,"paddingBottom":0,"paddingLeft":0,"paddingRight":0},
            "modifiers":{"shift":false,"ctrl":false,"alt":false,"superKey":false,"capsLock":false,"numLock":false}
        })).unwrap();
        let payloads = vec![
            encode_attached_native_input(
                &state,
                "remote",
                &NativeTerminalInput::Text {
                    text: "IME commit".into(),
                },
            )
            .unwrap(),
            encode_attached_native_input(&state, "remote", &key).unwrap(),
            encode_attached_native_paste(&state, "remote", "paste\nline").unwrap(),
            encode_attached_native_mouse(&state, "remote", &mouse).unwrap(),
        ];
        assert!(payloads.iter().all(|bytes| !bytes.is_empty()));
        let dir = tempdir().unwrap();
        let socket = dir.path().join("encoded.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let expected = payloads.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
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
                .write_all(format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes())
                .await
                .unwrap();
            for bytes in expected {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                match serde_json::from_str::<DaemonRequest>(line.trim()).unwrap() {
                    DaemonRequest::RemoteWrite {
                        session_id,
                        generation,
                        data,
                    } => {
                        assert_eq!(session_id, "remote");
                        assert_eq!(generation, 7);
                        assert_eq!(data, bytes);
                    }
                    other => panic!("generation bypass: {other:?}"),
                }
                let reply = serde_json::json!({"type":"remoteSessionError","failure":{"kind":"staleGeneration","message":"generation is now 8"}});
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<DaemonRequest>(line.trim()).unwrap(),
                DaemonRequest::RemoteResize {
                    generation: 7,
                    cols: 100,
                    rows: 30,
                    ..
                }
            ));
            write.write_all(b"{\"type\":\"remoteSessionError\",\"failure\":{\"kind\":\"disconnected\",\"message\":\"offline\"}}\n").await.unwrap();
        });
        let client = DaemonClient::new_with_socket(socket);
        for bytes in payloads {
            let error = client
                .write_terminal_at_generation("remote", Some(7), bytes)
                .await
                .unwrap_err();
            assert_eq!(error.details.unwrap()["kind"], "staleGeneration");
        }
        let error = client
            .resize_terminal_at_generation("remote", Some(7), 100, 30)
            .await
            .unwrap_err();
        assert_eq!(error.details.unwrap()["kind"], "disconnected");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        state.close_session("remote");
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
        let request_task =
            tokio::spawn(async move { client.send_request(DaemonRequest::Ping).await });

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
            crate::daemon::server::DaemonLockFile::try_lock(lock).expect("take the daemon lock");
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
    #[cfg(all(feature = "local-split-qa", feature = "native-terminal"))]
    #[test]
    fn a_daemon_busy_outcome_is_recorded_as_a_qa_receipt_for_the_armed_stall() {
        use crate::ipc::qa_barrier::{QaBarrierChannel, LISTENER_STALL_BARRIER};
        let root = tempdir().unwrap();
        std::fs::write(
            root.path().join(format!("{LISTENER_STALL_BARRIER}.arm.json")),
            json!({ "name": LISTENER_STALL_BARRIER, "runId": "run-q04", "operationId": "q04-run-q04" }).to_string(),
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
        // Pair locally without auto-configuring the workstation's relay connection.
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

        let pair_code = client
            .remote_create_pairing_code(Some(DevicePermission::Control))
            .await
            .expect("create pairing code");
        assert_eq!(pair_code.len(), 6);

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

        let error =
            DaemonClient::validate_existing_socket_path_for_uid(&symlinked_socket, current_uid)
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
    }

    #[test]
    fn test_attach_session_not_found_wrong_id() {
        let err = parse_attach_error_response(
            "Session 'other-id' not found".to_string(),
            None,
            None,
            "test-id",
        );
        assert_eq!(err.code, IpcErrorCode::InternalError);
        assert_eq!(err.message, "Session 'other-id' not found");
        assert!(err.details.is_none());
    }

    #[test]
    fn test_attach_arbitrary_error_not_session_not_found() {
        let err =
            parse_attach_error_response("Internal server error".to_string(), None, None, "test-id");
        assert_eq!(err.code, IpcErrorCode::InternalError);
        assert_eq!(err.message, "Internal server error");
        assert!(err.details.is_none());
    }

    #[test]
    fn test_attach_malformed_overlapping_not_found_message_does_not_panic() {
        // "Session ' not found" has length 19; prefix is 9, suffix is 10.
        // In the old code, slicing [9..19-10] was [9..9] or would panic on shorter overlapping messages.
        let err =
            parse_attach_error_response("Session ' not found".to_string(), None, None, "test-id");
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
    fn test_remote_set_active_selection_is_retry_safe() {
        let req = DaemonRequest::RemoteSetActiveSelection {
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
        assert!(request_is_retry_safe(&req));
    }

    #[test]
    fn test_remote_session_details_and_retry_are_retry_safe() {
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

        let (workspace_id, project_path) =
            tokio::time::timeout(Duration::from_secs(5), teardown_rx)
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
}

#[cfg(test)]
mod local_split_transport_tests {
    use super::*;

    #[cfg(unix)]
    fn stream_pair() -> (DaemonStream, DaemonStream) {
        tokio::net::UnixStream::pair().unwrap()
    }

    #[cfg(not(unix))]
    async fn stream_pair() -> (DaemonStream, DaemonStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap());
        let (client, accepted) = tokio::join!(client, listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, AsyncWrite};

    struct HeldWriter {
        inner: tokio::io::DuplexStream,
        stage: &'static str,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl AsyncWrite for HeldWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.stage == "write" {
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                }
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_write(cx, bytes)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.stage == "flush" {
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                }
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    struct HeldReader {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl tokio::io::AsyncRead for HeldReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncBufRead for HeldReader {
        fn poll_fill_buf(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<&[u8]>> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
            }
            Poll::Pending
        }
        fn consume(self: Pin<&mut Self>, _amount: usize) {}
    }

    fn identity() -> SplitIdentity {
        SplitIdentity {
            request_id: "98df3cfa-9ea5-4220-b2b6-365f70695e4f".into(),
            origin_epoch: "7".into(),
            expires_at_unix_ms: 601_000,
        }
    }

    fn prepared() -> PreparedLocalSplit {
        PreparedLocalSplit {
            identity: identity(),
            workspace_id: "fixture".into(),
            worktree: None,
            cwd: "/fixture".into(),
            shell: None,
            cols: 80,
            rows: 24,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn local_split_reliability_wire_deadline_transport() {
        for stage in ["write", "flush", "read", "handshakeRead", "connect"] {
            let (stream, mut peer) = tokio::io::duplex(4096);
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let mut tasks = tokio::task::JoinSet::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
            tasks.spawn(async move {
                let identity = identity();
                if stage == "connect" {
                    return split_until(
                        deadline,
                        Some(&identity),
                        "connect",
                        SplitDelivery::NotSent,
                        async move {
                            let _owned_socket = stream;
                            entered_tx.send(()).unwrap();
                            std::future::pending::<Result<DaemonResponse, IpcError>>().await
                        },
                    )
                    .await;
                }
                let mut writer = HeldWriter {
                    inner: stream,
                    stage,
                    entered: Some(entered_tx),
                };
                let mut reader = HeldReader {
                    entered: if stage == "read" || stage == "handshakeRead" {
                        writer.entered.take()
                    } else {
                        None
                    },
                };
                split_exchange_until(
                    &mut reader,
                    &mut writer,
                    &DaemonRequest::SpawnOperationStatus {
                        client_request_id: identity.request_id.clone(),
                        origin_epoch: 7,
                        expires_at_unix_ms: identity.expires_at_unix_ms,
                    },
                    Some(&identity),
                    deadline,
                    stage == "handshakeRead",
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(5), entered_rx)
                .await
                .unwrap()
                .unwrap();
            tokio::time::advance(Duration::from_secs(9)).await;
            let error = tasks.join_next().await.unwrap().unwrap().unwrap_err();
            assert_eq!(error.code, IpcErrorCode::SpawnAttemptTimeout);
            let details = error.details.unwrap();
            assert_eq!(details["stage"], stage);
            assert_eq!(
                details["delivery"],
                if stage == "connect" || stage == "handshakeRead" {
                    "notSent"
                } else {
                    "ambiguous"
                }
            );
            let mut discarded = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), peer.read_to_end(&mut discarded))
                .await
                .unwrap()
                .unwrap();
            assert!(tasks.is_empty());
            eprintln!(
                "LOCAL_SPLIT_TRANSPORT stage={stage} socket_disposed=true workers_joined=true"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn local_split_reliability_expired_before_write_is_not_sent() {
        let (mut writer, mut peer) = tokio::io::duplex(64);
        let (reader, _keepalive) = tokio::io::duplex(64);
        let mut reader = BufReader::new(reader);
        let error = split_exchange_until(
            &mut reader,
            &mut writer,
            &DaemonRequest::Ping,
            Some(&identity()),
            tokio::time::Instant::now(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(error.details.unwrap()["delivery"], "notSent");
        drop(writer);
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    struct Fixture {
        root: tempfile::TempDir,
        #[cfg(unix)]
        listener: tokio::net::UnixListener,
        #[cfg(not(unix))]
        listener: tokio::net::TcpListener,
        client: DaemonClient,
    }

    impl Fixture {
        async fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("transport");
            #[cfg(unix)]
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            #[cfg(not(unix))]
            let listener = {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                fs::write(&path, listener.local_addr().unwrap().port().to_string()).unwrap();
                // The daemon publishes daemon.token beside its port; a client bound to this
                // endpoint presents the token found beside it (read_transport_token_for).
                fs::write(
                    path.with_file_name("daemon.token"),
                    "fixture-transport-token",
                )
                .unwrap();
                listener
            };
            Self {
                root,
                listener,
                client: DaemonClient::new_with_socket(path),
            }
        }

        async fn accept(&self, capable: bool) -> ActiveConnection {
            let (stream, _) = self.listener.accept().await.unwrap();
            let (reader, writer) = stream.into_split();
            let mut connection = ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(reader),
                writer,
            };
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::Handshake {
                    version: DAEMON_PROTOCOL_VERSION,
                    ..
                }
            ));
            reply(
                &mut connection,
                json!({"type":"handshakeOk", "version":DAEMON_PROTOCOL_VERSION,
                "pid":1, "epoch":7, "capabilities": if capable { vec![LOCAL_SPLIT_LIFECYCLE_CAPABILITY] } else { vec![] },
                "admissionTimeUnixMs":1000}),
            )
            .await;
            connection
        }
    }

    async fn read_request(connection: &mut ActiveConnection) -> DaemonRequest {
        let mut line = String::new();
        assert!(connection.reader.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }

    async fn reply(connection: &mut ActiveConnection, value: serde_json::Value) {
        connection
            .writer
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn eof(connection: &mut ActiveConnection) {
        let mut line = String::new();
        assert_eq!(connection.reader.read_line(&mut line).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn local_split_reliability_isolated_lifecycle_bypasses_general_slot() {
        let fixture = Fixture::new().await;
        let general = fixture.client.connection.lock().await;
        let interactive = fixture.client.interactive_connection.lock().await;
        let action = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
            assert_eq!(
                fixture
                    .client
                    .prepare_local_split_until(&identity().request_id, deadline)
                    .await
                    .unwrap(),
                identity()
            );
            let error = fixture
                .client
                .create_local_split_until(&prepared(), deadline)
                .await
                .unwrap_err();
            assert_eq!(error.code, IpcErrorCode::SpawnRequestConflict);
            assert_eq!(error.details.unwrap()["delivery"], "confirmed");
            assert!(matches!(
                fixture
                    .client
                    .local_split_status_until(&identity(), deadline)
                    .await
                    .unwrap(),
                SplitOperationResult::Pending {
                    cancel_requested: false
                }
            ));
            assert!(matches!(
                fixture
                    .client
                    .cancel_local_split_until(&identity(), deadline)
                    .await
                    .unwrap(),
                SplitOperationResult::Pending {
                    cancel_requested: true
                }
            ));
        };
        let peer = async {
            let mut connection = fixture.accept(true).await;
            eof(&mut connection).await;
            // Create reconciles with the daemon before it writes: the create stage's first
            // request is a status probe, and only an `absent`/`canCreate` answer lets the
            // Spawn follow on the next dedicated connection.
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::SpawnOperationStatus { .. }
            ));
            reply(
                &mut connection,
                json!({"type":"spawnOperationOk", "operation":{"state":"absent", "canCreate":true}}),
            )
            .await;
            eof(&mut connection).await;
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::Spawn {
                    local_split: Some(LocalSplitEnvelope {
                        origin_epoch: 7,
                        remaining_ms: 1..=9000,
                        ..
                    }),
                    ..
                }
            ));
            reply(
                &mut connection,
                json!({"type":"error", "message":"conflict", "code":"SPAWN_REQUEST_CONFLICT"}),
            )
            .await;
            eof(&mut connection).await;
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::SpawnOperationStatus { .. }
            ));
            reply(
                &mut connection,
                json!({"type":"spawnOperationOk", "operation":{"state":"pending", "cancelRequested":false}}),
            )
            .await;
            eof(&mut connection).await;
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::CancelSpawnOperation { .. }
            ));
            reply(
                &mut connection,
                json!({"type":"spawnOperationOk", "operation":{"state":"pending", "cancelRequested":true}}),
            )
            .await;
            eof(&mut connection).await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();
        assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
        drop((general, interactive));
        drop(fixture.listener);
        fixture.root.close().unwrap();
        eprintln!("LOCAL_SPLIT_TRANSPORT isolated=true sockets_disposed=5 cleanup=true");
    }

    #[tokio::test]
    async fn local_split_reliability_unsupported_sends_no_create() {
        let fixture = Fixture::new().await;
        let action = async {
            let error = fixture
                .client
                .create_local_split_until(
                    &prepared(),
                    tokio::time::Instant::now() + Duration::from_secs(9),
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, IpcErrorCode::UnsupportedCapability);
            assert_eq!(error.details.unwrap()["delivery"], "notSent");
        };
        let peer = async {
            let mut connection = fixture.accept(false).await;
            eof(&mut connection).await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();
        assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[tokio::test]
    async fn local_split_reliability_attach_deadline_disposes_private_socket() {
        for handshake_stall in [true, false] {
            let fixture = Fixture::new().await;
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let client = fixture.client.clone();
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn(async move {
                client
                    .attach_until(
                        "owned-backend",
                        None,
                        tokio::time::Instant::now() + Duration::from_secs(4),
                        false,
                    )
                    .await
            });
            let peer = async {
                let mut connection = if handshake_stall {
                    let (stream, _) = fixture.listener.accept().await.unwrap();
                    let (reader, writer) = stream.into_split();
                    let mut connection = ActiveConnection {
                        capabilities: Vec::new(),
                        reader: BufReader::new(reader),
                        writer,
                    };
                    assert!(matches!(
                        read_request(&mut connection).await,
                        DaemonRequest::Handshake { .. }
                    ));
                    connection
                } else {
                    let mut connection = fixture.accept(true).await;
                    assert!(matches!(
                        read_request(&mut connection).await,
                        DaemonRequest::Attach {
                            session_id,
                            after_sequence: None,
                            ..
                        } if session_id == "owned-backend"
                    ));
                    connection
                };
                entered_tx.send(()).unwrap();
                eof(&mut connection).await;
            };
            let check = async {
                entered_rx.await.unwrap();
                tokio::time::pause();
                struct ResumeClock;
                impl Drop for ResumeClock {
                    fn drop(&mut self) {
                        tokio::time::resume();
                    }
                }
                let clock = ResumeClock;
                tokio::time::advance(Duration::from_secs(4)).await;
                let result = tasks.join_next().await.unwrap().unwrap();
                drop(clock);
                let error = match result {
                    Err(error) => error,
                    Ok(attachment) => {
                        attachment.stream_task.abort();
                        panic!("stalled attach unexpectedly succeeded");
                    }
                };
                let details = error.details.unwrap();
                assert_eq!(error.code, IpcErrorCode::SpawnAttemptTimeout);
                assert_eq!(
                    details["stage"],
                    if handshake_stall {
                        "handshakeRead"
                    } else {
                        "read"
                    }
                );
                assert_eq!(
                    details["delivery"],
                    if handshake_stall {
                        "notSent"
                    } else {
                        "ambiguous"
                    }
                );
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(peer, check);
            })
            .await
            .unwrap();
            assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
            assert!(tasks.is_empty());
            drop(fixture.listener);
            fixture.root.close().unwrap();
            eprintln!(
                "LOCAL_SPLIT_TRANSPORT attach_stall=true socket_disposed=true no_close=true cleanup=true"
            );
        }
    }

    #[tokio::test]
    async fn local_split_reliability_attach_stream_outlives_deadline_and_disposes_on_drop() {
        let fixture = Fixture::new().await;
        let (attached_tx, attached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let action = async {
            let attachment = fixture
                .client
                .attach_until(
                    "owned-backend",
                    Some(17),
                    tokio::time::Instant::now() + Duration::from_secs(4),
                    false,
                )
                .await
                .unwrap();
            assert_eq!(attachment.session_id, "owned-backend");
            assert_eq!(attachment.epoch, 7);
            attached_tx.send(()).unwrap();
            release_rx.await.unwrap();
            assert!(!attachment.stream_task.is_finished());
            drop(attachment.messages);
            attachment.stream_task.await.unwrap();
        };
        let peer = async {
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::Attach {
                    after_sequence: Some(17),
                    ..
                }
            ));
            reply(
                &mut connection,
                json!({"type":"attachOk", "epoch":7, "sessionId":"owned-backend",
                "startSequence":17, "endSequence":17, "gap":null, "history":"", "historySegments":[],
                "ptyCols":80, "ptyRows":24, "remoteGeneration":null}),
            )
            .await;
            attached_rx.await.unwrap();
            tokio::time::pause();
            struct ResumeClock;
            impl Drop for ResumeClock {
                fn drop(&mut self) {
                    tokio::time::resume();
                }
            }
            let clock = ResumeClock;
            tokio::time::advance(Duration::from_secs(10)).await;
            let mut byte = [0_u8; 1];
            std::future::poll_fn(|cx| {
                let mut buffer = tokio::io::ReadBuf::new(&mut byte);
                match tokio::io::AsyncRead::poll_read(
                    Pin::new(&mut connection.reader),
                    cx,
                    &mut buffer,
                ) {
                    Poll::Pending => Poll::Ready(()),
                    Poll::Ready(result) => panic!(
                        "attachment lost its write half or sent unexpected control: {result:?}"
                    ),
                }
            })
            .await;
            drop(clock);
            release_tx.send(()).unwrap();
            eof(&mut connection).await;
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();
        assert!(!fixture.client.upgrade_requested.load(Ordering::SeqCst));
        drop(fixture.listener);
        fixture.root.close().unwrap();
        eprintln!(
            "LOCAL_SPLIT_TRANSPORT attach_stream_retained=true receiver_drop_disposes=true cleanup=true"
        );
    }

    #[tokio::test]
    async fn local_split_reliability_lost_create_reply_is_ambiguous_without_retry() {
        let fixture = Fixture::new().await;
        let action = async {
            let error = fixture
                .client
                .create_local_split_until(
                    &prepared(),
                    tokio::time::Instant::now() + Duration::from_secs(9),
                )
                .await
                .unwrap_err();
            assert_eq!(error.details.unwrap()["delivery"], "ambiguous");
            assert!(matches!(
                fixture
                    .client
                    .local_split_status_until(
                        &identity(),
                        tokio::time::Instant::now() + Duration::from_secs(9)
                    )
                    .await
                    .unwrap(),
                SplitOperationResult::Pending { .. }
            ));
        };
        let peer = async {
            // The create stage reconciles first: one status probe, then exactly one Spawn write.
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::SpawnOperationStatus { .. }
            ));
            reply(
                &mut connection,
                json!({"type":"spawnOperationOk", "operation":{"state":"absent", "canCreate":true}}),
            )
            .await;
            eof(&mut connection).await;
            let mut connection = fixture.accept(true).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::Spawn { .. }
            ));
            drop(connection);
            let mut connection = fixture.accept(true).await;
            assert!(
                matches!(
                    read_request(&mut connection).await,
                    DaemonRequest::SpawnOperationStatus { .. }
                ),
                "Create was retransmitted"
            );
            reply(
                &mut connection,
                json!({"type":"spawnOperationOk", "operation":{"state":"pending", "cancelRequested":false}}),
            )
            .await;
            eof(&mut connection).await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[tokio::test]
    async fn test_attach_stream_terminates_when_receiver_dropped() {
        let fixture = Fixture::new().await;
        let (attached_tx, attached_rx) = tokio::sync::oneshot::channel();
        let action = async {
            let attachment = fixture
                .client
                .attach("session-cancel-test", Some(10))
                .await
                .unwrap();
            assert_eq!(attachment.session_id, "session-cancel-test");
            assert_eq!(attachment.epoch, 7);
            assert!(!attachment.stream_task.is_finished());
            attached_tx.send(()).unwrap();
            // Dropping the receiver channel must cause the stream task to exit promptly,
            // even when the server sends no data and keeps the connection open.
            drop(attachment.messages);
            tokio::time::timeout(Duration::from_secs(2), attachment.stream_task)
                .await
                .expect("stream_task must terminate upon receiver drop without waiting for socket input")
                .unwrap();
        };
        let peer = async {
            let mut connection = fixture.accept(false).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::Attach {
                    ref session_id,
                    after_sequence: Some(10),
                    ..
                } if session_id == "session-cancel-test"
            ));
            reply(
                &mut connection,
                json!({
                    "type": "attachOk",
                    "epoch": 7,
                    "sessionId": "session-cancel-test",
                    "startSequence": 10,
                    "endSequence": 10,
                    "gap": null,
                    "history": "",
                    "historySegments": [],
                    "ptyCols": 80,
                    "ptyRows": 24,
                    "remoteGeneration": null,
                }),
            )
            .await;
            attached_rx.await.unwrap();
            // Peer keeps connection open without sending bytes.
            // When stream_task terminates, its write_half is dropped, so the peer sees EOF on read.
            eof(&mut connection).await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[tokio::test]
    async fn test_describe_session_preserves_structured_error_code_and_details() {
        let fixture = Fixture::new().await;
        let action = async {
            // 1. describe_session preserves SESSION_NOT_FOUND code and details
            let err = fixture
                .client
                .describe_session("missing-session")
                .await
                .unwrap_err();
            assert_eq!(err.code, IpcErrorCode::SessionNotFound);
            assert_eq!(
                err.details.as_ref().unwrap()["sessionId"],
                "missing-session"
            );

            // 2. describe_session_identity preserves SESSION_NOT_FOUND code and details
            let err_ident = fixture
                .client
                .describe_session_identity("missing-session")
                .await
                .unwrap_err();
            assert_eq!(err_ident.code, IpcErrorCode::SessionNotFound);
            assert_eq!(
                err_ident.details.as_ref().unwrap()["sessionId"],
                "missing-session"
            );
        };
        let peer = async {
            let mut connection = fixture.accept(false).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::DescribeSession { ref session_id } if session_id == "missing-session"
            ));
            reply(
                &mut connection,
                json!({
                    "type": "error",
                    "message": "Session 'missing-session' not found",
                    "code": "SESSION_NOT_FOUND",
                    "details": {
                        "source": "daemon_describe",
                        "kind": "session_not_found",
                        "sessionId": "missing-session",
                    }
                }),
            )
            .await;

            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::DescribeSession { ref session_id } if session_id == "missing-session"
            ));
            reply(
                &mut connection,
                json!({
                    "type": "error",
                    "message": "Session 'missing-session' not found",
                    "code": "SESSION_NOT_FOUND",
                    "details": {
                        "source": "daemon_describe",
                        "kind": "session_not_found",
                        "sessionId": "missing-session",
                    }
                }),
            )
            .await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[tokio::test]
    async fn test_upgrade_invalidation_clears_local_and_interactive_cached_connections() {
        let fixture = Fixture::new().await;
        let session_id = "test-upgrade-inval-session";

        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;

        let (reader, writer) = client_stream.into_split();
        fixture.client.local_connections.lock().insert(
            session_id.into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );

        let remote_slot = Arc::new(RemoteSessionSlot {
            connection: Mutex::new(None),
            permits: parking_lot::Mutex::new(ClientQueuePermits {
                allocated_entries: 0,
                allocated_bytes: 0,
            }),
            active_refs: std::sync::atomic::AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        });
        fixture
            .client
            .remote_connections
            .lock()
            .insert(session_id.into(), remote_slot);

        #[cfg(unix)]
        let (spawn_client_stream, spawn_server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (spawn_client_stream, spawn_server_stream) = stream_pair().await;

        let (spawn_reader, spawn_writer) = spawn_client_stream.into_split();
        let spawn_gen = fixture.client.spawn_connections.current_generation();
        fixture.client.spawn_connections.put_idle(
            ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(spawn_reader),
                writer: spawn_writer,
            },
            spawn_gen,
        );

        assert!(!fixture.client.local_connections.lock().is_empty());
        assert!(!fixture.client.remote_connections.lock().is_empty());
        assert_eq!(fixture.client.spawn_connections.idle_len(), 1);

        fixture.client.invalidate_cached_connections().await;

        assert!(fixture.client.local_connections.lock().is_empty());
        assert!(fixture.client.remote_connections.lock().is_empty());
        assert!(fixture.client.connection.lock().await.is_none());
        assert!(fixture.client.interactive_connection.lock().await.is_none());
        assert_eq!(fixture.client.spawn_connections.idle_len(), 0);

        drop(spawn_server_stream);
        drop(server_stream);
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[tokio::test]
    async fn spawn_connection_pool_runs_concurrent_spawns_in_parallel_and_reuses_idle_slots() {
        let fixture = Fixture::new().await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let peer = async {
            let mut handlers = Vec::new();
            for _ in 0..2 {
                let (stream, _) = fixture.listener.accept().await.unwrap();
                let barrier = Arc::clone(&barrier);
                handlers.push(tokio::spawn(async move {
                    let (reader, writer) = stream.into_split();
                    let mut conn = ActiveConnection {
                        capabilities: Vec::new(),
                        reader: BufReader::new(reader),
                        writer,
                    };
                    assert!(matches!(
                        read_request(&mut conn).await,
                        DaemonRequest::Handshake {
                            version: DAEMON_PROTOCOL_VERSION,
                            ..
                        }
                    ));
                    reply(
                        &mut conn,
                        json!({
                            "type": "handshakeOk",
                            "version": DAEMON_PROTOCOL_VERSION,
                            "pid": 1,
                            "epoch": 7,
                            "capabilities": [HANDSHAKE_FULL_CAPABILITIES_V1],
                            "admissionTimeUnixMs": 1000
                        }),
                    )
                    .await;

                    let mut first_spawn = true;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let read = conn.reader.read_line(&mut line).await.unwrap();
                        if read == 0 {
                            break;
                        }
                        let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                        let client_request_id = match req {
                            DaemonRequest::Spawn {
                                client_request_id, ..
                            } => client_request_id,
                            other => panic!("unexpected spawn pool request: {other:?}"),
                        };
                        if first_spawn {
                            first_spawn = false;
                            // Both concurrent spawns must reach the server simultaneously;
                            // serializing on a single connection deadlocks here.
                            barrier.wait().await;
                        }
                        let session_id = format!("session-{client_request_id}");
                        reply(
                            &mut conn,
                            json!({
                                "type": "spawnOk",
                                "sessionId": session_id,
                                "epoch": 7,
                                "session": {
                                    "sessionId": session_id,
                                    "workspaceId": "ws-pool",
                                    "worktree": null,
                                    "cwd": null,
                                    "cols": 80,
                                    "rows": 24,
                                    "running": true,
                                    "startSequence": null,
                                    "endSequence": null
                                }
                            }),
                        )
                        .await;
                    }
                }));
            }
            for handler in handlers {
                handler.await.unwrap();
            }
        };

        let spawn_opts = || crate::daemon::session_service::SpawnOptions {
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
        };

        let action = async {
            let (first, second) = tokio::join!(
                fixture.client.spawn_terminal_with_startup(
                    "req-1".into(),
                    "ws-pool".into(),
                    spawn_opts(),
                    None,
                    None,
                ),
                fixture.client.spawn_terminal_with_startup(
                    "req-2".into(),
                    "ws-pool".into(),
                    spawn_opts(),
                    None,
                    None,
                ),
            );
            assert_eq!(first.unwrap().session_id, "session-req-1");
            assert_eq!(second.unwrap().session_id, "session-req-2");
            assert_eq!(fixture.client.spawn_connections.idle_len(), 2);

            // A third spawn reuses one of the two cached idle connections (no 3rd accept).
            let third = fixture
                .client
                .spawn_terminal_with_startup(
                    "req-3".into(),
                    "ws-pool".into(),
                    spawn_opts(),
                    None,
                    None,
                )
                .await
                .unwrap();
            assert_eq!(third.session_id, "session-req-3");
            assert_eq!(fixture.client.spawn_connections.idle_len(), 2);

            // Invalidation closes every pooled connection so server tasks observe EOF.
            fixture.client.invalidate_cached_connections().await;
            assert_eq!(fixture.client.spawn_connections.idle_len(), 0);
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(peer, action);
        })
        .await
        .unwrap();

        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    /// A paste probes `supports_paste_cancel` before its first byte, and the keys typed after it
    /// wait for the paste. The probe must answer from the epoch's handshake capabilities while an
    /// unrelated request still holds the shared general connection.
    #[tokio::test]
    async fn paste_capability_probe_does_not_wait_for_a_busy_general_connection() {
        let fixture = Fixture::new().await;
        let (request_seen_tx, request_seen) = tokio::sync::oneshot::channel();
        let (release_tx, release) = tokio::sync::oneshot::channel::<()>();

        let peer = async {
            let (stream, _) = fixture.listener.accept().await.unwrap();
            let (reader, writer) = stream.into_split();
            let mut conn = ActiveConnection {
                capabilities: Vec::new(),
                reader: BufReader::new(reader),
                writer,
            };
            assert!(matches!(
                read_request(&mut conn).await,
                DaemonRequest::Handshake { .. }
            ));
            reply(
                &mut conn,
                json!({
                    "type": "handshakeOk",
                    "version": DAEMON_PROTOCOL_VERSION,
                    "pid": 1,
                    "epoch": 7,
                    "capabilities": [
                        HANDSHAKE_FULL_CAPABILITIES_V1,
                        crate::daemon::protocol::PASTE_CANCEL_CAPABILITY
                    ],
                    "admissionTimeUnixMs": 1000
                }),
            )
            .await;
            // The general request arrives and is left unanswered until the probe has returned.
            assert!(matches!(
                read_request(&mut conn).await,
                DaemonRequest::ListSessions
            ));
            request_seen_tx.send(()).unwrap();
            release.await.unwrap();
            reply(
                &mut conn,
                json!({ "type": "listSessionsOk", "epoch": 7, "sessions": [] }),
            )
            .await;
        };

        let busy = fixture.client.list_sessions();
        let probe = async {
            request_seen.await.unwrap();
            let supported = tokio::time::timeout(
                Duration::from_secs(5),
                fixture.client.supports_paste_cancel(),
            )
            .await
            .expect("the probe answered while the general connection was busy");
            release_tx.send(()).unwrap();
            supported
        };

        let (_, sessions, supported) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(peer, busy, probe)
        })
        .await
        .unwrap();
        assert!(sessions.unwrap().is_empty());
        assert!(supported);
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[tokio::test]
    async fn supports_capability_uses_handshake_cache_and_falls_back_once_for_legacy_daemons() {
        // 1. Modern daemon advertising HANDSHAKE_FULL_CAPABILITIES_V1: 0 GetCapabilities RPCs.
        {
            let fixture = Fixture::new().await;
            let get_caps_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let peer_calls = Arc::clone(&get_caps_calls);

            let peer = async {
                let (stream, _) = fixture.listener.accept().await.unwrap();
                let (reader, writer) = stream.into_split();
                let mut conn = ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                };
                assert!(matches!(
                    read_request(&mut conn).await,
                    DaemonRequest::Handshake {
                        version: DAEMON_PROTOCOL_VERSION,
                        ..
                    }
                ));
                reply(
                    &mut conn,
                    json!({
                        "type": "handshakeOk",
                        "version": DAEMON_PROTOCOL_VERSION,
                        "pid": 1,
                        "epoch": 7,
                        "capabilities": [
                            HANDSHAKE_FULL_CAPABILITIES_V1,
                            crate::daemon::protocol::AGENT_LAUNCH_CAPABILITY,
                            crate::daemon::protocol::CONTROL_STREAM_CAPABILITY
                        ],
                        "admissionTimeUnixMs": 1000
                    }),
                )
                .await;
                let mut line = String::new();
                if conn.reader.read_line(&mut line).await.unwrap() > 0 {
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    if matches!(req, DaemonRequest::GetCapabilities) {
                        peer_calls.fetch_add(1, Ordering::SeqCst);
                    }
                    panic!("modern daemon should receive zero requests, got: {req:?}");
                }
            };

            let action = async {
                assert!(fixture.client.supports_agent_launch().await);
                assert!(fixture.client.supports_control_stream().await);
                assert!(!fixture.client.supports_paste_cancel().await);
                assert!(!fixture.client.supports_setup_command().await);
                assert!(!fixture.client.supports_terminal_continue().await);
                // Repeat calls still hit cache with zero RPCs.
                assert!(fixture.client.supports_agent_launch().await);
                assert!(!fixture.client.supports_paste_cancel().await);
                fixture.client.invalidate_cached_connections().await;
            };

            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(peer, action);
            })
            .await
            .unwrap();
            assert_eq!(get_caps_calls.load(Ordering::SeqCst), 0);
            drop(fixture.listener);
            fixture.root.close().unwrap();
        }

        // 2. Legacy daemon without HANDSHAKE_FULL_CAPABILITIES_V1: at most 1 GetCapabilities RPC.
        {
            let fixture = Fixture::new().await;
            let get_caps_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let peer_calls = Arc::clone(&get_caps_calls);

            let peer = async {
                let (stream, _) = fixture.listener.accept().await.unwrap();
                let (reader, writer) = stream.into_split();
                let mut conn = ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                };
                assert!(matches!(
                    read_request(&mut conn).await,
                    DaemonRequest::Handshake {
                        version: DAEMON_PROTOCOL_VERSION,
                        ..
                    }
                ));
                reply(
                    &mut conn,
                    json!({
                        "type": "handshakeOk",
                        "version": DAEMON_PROTOCOL_VERSION,
                        "pid": 1,
                        "epoch": 7,
                        "capabilities": [],
                        "admissionTimeUnixMs": 1000
                    }),
                )
                .await;

                let mut line = String::new();
                while conn.reader.read_line(&mut line).await.unwrap() > 0 {
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    match req {
                        DaemonRequest::GetCapabilities => {
                            peer_calls.fetch_add(1, Ordering::SeqCst);
                            reply(
                                &mut conn,
                                json!({
                                    "type": "capabilitiesOk",
                                    "capabilities": [
                                        crate::daemon::protocol::AGENT_LAUNCH_CAPABILITY,
                                        crate::daemon::protocol::PASTE_CANCEL_CAPABILITY
                                    ]
                                }),
                            )
                            .await;
                        }
                        other => panic!("unexpected legacy capability probe request: {other:?}"),
                    }
                    line.clear();
                }
            };

            let action = async {
                assert!(fixture.client.supports_agent_launch().await);
                assert!(fixture.client.supports_paste_cancel().await);
                assert!(!fixture.client.supports_control_stream().await);
                assert!(!fixture.client.supports_setup_command().await);
                assert!(!fixture.client.supports_terminal_continue().await);
                // Repeated calls must reuse the merged capability set with no extra RPC.
                assert!(fixture.client.supports_agent_launch().await);
                assert!(!fixture.client.supports_control_stream().await);
                fixture.client.invalidate_cached_connections().await;
            };

            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(peer, action);
            })
            .await
            .unwrap();
            assert_eq!(get_caps_calls.load(Ordering::SeqCst), 1);
            drop(fixture.listener);
            fixture.root.close().unwrap();
        }
    }

    #[tokio::test]
    async fn test_upgrade_invalidation_allows_subsequent_write_to_reconnect_freshly() {
        let fixture = Fixture::new().await;
        let session_id = "test-reconnect-session";

        #[cfg(unix)]
        let (client_stream, server_stream) = stream_pair();
        #[cfg(not(unix))]
        let (client_stream, server_stream) = stream_pair().await;

        let (reader, writer) = client_stream.into_split();
        drop(server_stream);

        fixture.client.local_connections.lock().insert(
            session_id.into(),
            Arc::new(LocalSessionSlot {
                connection: Mutex::new(Some(ActiveConnection {
                    capabilities: Vec::new(),
                    reader: BufReader::new(reader),
                    writer,
                })),
                active_refs: std::sync::atomic::AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            }),
        );

        fixture.client.invalidate_cached_connections().await;
        assert!(fixture.client.local_connections.lock().is_empty());

        let action = async {
            let resp = fixture
                .client
                .send_interactive_request(DaemonRequest::Write {
                    session_id: session_id.into(),
                    data: b"fresh write".to_vec(),
                })
                .await
                .unwrap();
            assert!(matches!(resp, DaemonResponse::WriteOk));
        };

        let peer = async {
            let mut connection = fixture.accept(false).await;
            assert!(matches!(
                read_request(&mut connection).await,
                DaemonRequest::Write { ref session_id, ref data }
                    if session_id == "test-reconnect-session" && data == b"fresh write"
            ));
            reply(&mut connection, json!({ "type": "writeOk" })).await;
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(action, peer);
        })
        .await
        .unwrap();

        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retiring_predecessor_handshake_reconnects_to_successor() {
        let fixture = Fixture::new().await;
        let predecessor = Arc::new(crate::daemon::server::DaemonServer::new());
        let (retired_tx, retired_rx) = tokio::sync::oneshot::channel();
        let retired_tx = std::sync::Mutex::new(Some(retired_tx));
        predecessor.handover_manager.set_retirement_action(move || {
            retired_tx.lock().unwrap().take().unwrap().send(()).unwrap();
        });
        predecessor
            .handover_manager
            .force_prepared_for_test(fixture.root.path().join("legacy.sock"));
        predecessor
            .handover_manager
            .commit_handover_v5(&Arc::new(crate::terminal::TerminalService::default()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), retired_rx)
            .await
            .unwrap()
            .unwrap();
        let peer = async {
            let (stream, _) = fixture.listener.accept().await.unwrap();
            predecessor.handle_client(stream).await;
            let mut successor = fixture.accept(false).await;
            assert!(matches!(
                read_request(&mut successor).await,
                DaemonRequest::Ping
            ));
            reply(&mut successor, json!({ "type": "pong" })).await;
        };
        let action = async {
            let mut connection = fixture.client.connect_and_handshake().await.unwrap();
            assert!(matches!(
                connection.request(&DaemonRequest::Ping).await.unwrap(),
                DaemonResponse::Pong
            ));
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(peer, action);
        })
        .await
        .unwrap();
        drop(fixture.listener);
        fixture.root.close().unwrap();
    }

    #[cfg(all(test, feature = "local-split-qa"))]
    #[test]
    fn qa_forwarder_socket_resolves_under_validated_task_owned_profile() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("task-profile");
        let data = profile.join("data");
        let runtime = profile.join("runtime");
        let forwarder = profile.join("forwarder");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&forwarder).unwrap();
        let socket = forwarder.join("daemon.sock");

        let resolved = DaemonClient::resolve_qa_forwarder_socket_path_from(
            Some(&socket),
            Some(&data),
            Some(&runtime),
        );
        assert_eq!(resolved, Some(socket.clone()));
    }

    #[cfg(all(test, feature = "local-split-qa"))]
    #[test]
    fn qa_forwarder_socket_rejects_paths_outside_task_profile() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("task-profile");
        let data = profile.join("data");
        let runtime = profile.join("runtime");
        let outside = root.path().join("outside-forwarder");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let socket = outside.join("daemon.sock");

        let resolved = DaemonClient::resolve_qa_forwarder_socket_path_from(
            Some(&socket),
            Some(&data),
            Some(&runtime),
        );
        assert_eq!(resolved, None);
    }
}

#[cfg(test)]
mod forwarded_timeout_tests {
    use super::*;

    #[test]
    fn a_forwarded_request_waits_as_long_as_the_request_it_wraps() {
        let turn = DaemonRequest::SupervisorChatV1 {
            op: ferryx_hub::supervisor_chat::ops::ChatOp::SendTurn {
                thread_id: "t".into(),
                input: serde_json::from_value(serde_json::json!({ "prompt": "p" })).unwrap(),
            },
            supervisor_id: None,
        };
        let forwarded = DaemonRequest::SupervisorBots {
            request: crate::daemon::protocol::SupervisorBotsAction::Forward {
                supervisor_id: "work".into(),
                request: Box::new(turn),
            },
        };
        assert_eq!(
            request_timeout(&forwarded),
            SUPERVISOR_CHAT_TURN_REQUEST_TIMEOUT
        );
    }
}

/// A chat send stays open for the whole reply; the desktop's other requests must not wait for it.
#[cfg(all(test, unix))]
mod turn_connection_tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::{mpsc, Notify};

    const BOUND: Duration = Duration::from_secs(10);

    /// A daemon that answers everything at once except a send, which it holds until released. A
    /// send or cancel naming a bot is refused first as hosted elsewhere when `elsewhere` is set.
    async fn fake_daemon(
        listener: tokio::net::UnixListener,
        elsewhere: bool,
        held: mpsc::UnboundedSender<()>,
        release: Arc<Notify>,
    ) {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (held, release) = (held.clone(), release.clone());
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let kind = request["type"].as_str().unwrap_or_default();
                    let forwarded = kind == "supervisorBots";
                    let send = line.contains("\"sendTurn\"");
                    let answer = match kind {
                        "handshake" => serde_json::to_value(DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: vec![
                                crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY.into(),
                            ],
                            admission_time_unix_ms: None,
                        }),
                        "getCapabilities" => serde_json::to_value(DaemonResponse::CapabilitiesOk {
                            capabilities: vec![
                                crate::agent_control::fence::SUPERVISOR_BOTS_CAPABILITY.into(),
                            ],
                        }),
                        _ if elsewhere && !forwarded && line.contains("\"work\"") => {
                            serde_json::to_value(DaemonResponse::Error {
                                message: "hosted elsewhere".into(),
                                code: Some(ferryx_hub::holder::SUPERVISOR_NOT_HOSTED.into()),
                                details: None,
                            })
                        }
                        _ => {
                            if send {
                                held.send(()).unwrap();
                                release.notified().await;
                            }
                            let value = serde_json::json!({});
                            serde_json::to_value(if forwarded {
                                DaemonResponse::SupervisorControlOk {
                                    result: serde_json::to_value(Some(
                                        DaemonResponse::SupervisorChatOk { value },
                                    ))
                                    .unwrap(),
                                }
                            } else {
                                DaemonResponse::SupervisorChatOk { value }
                            })
                        }
                    }
                    .unwrap();
                    writer
                        .write_all(format!("{answer}\n").as_bytes())
                        .await
                        .unwrap();
                }
            });
        }
    }

    async fn others_are_answered_during_a_send(elsewhere: bool) {
        use ferryx_hub::supervisor_chat::ops::ChatOp;
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("turn.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (held, mut send_held) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let daemon = tokio::spawn(fake_daemon(listener, elsewhere, held, release.clone()));
        let client = Arc::new(DaemonClient::new_with_socket(socket));
        let chat = |op| DaemonRequest::SupervisorChatV1 {
            op,
            supervisor_id: Some("work".into()),
        };
        let send = chat(ChatOp::SendTurn {
            thread_id: "t".into(),
            input: serde_json::from_value(serde_json::json!({ "prompt": "p" })).unwrap(),
        });
        let sending = tokio::spawn({
            let client = client.clone();
            async move { crate::ipc::supervisor::send(&client, send).await }
        });
        tokio::time::timeout(BOUND, send_held.recv())
            .await
            .expect("the send reaches the daemon")
            .unwrap();

        for request in [
            chat(ChatOp::CancelTurn {
                thread_id: "t".into(),
                request_id: "r".into(),
            }),
            DaemonRequest::SupervisorSnapshot {
                supervisor_id: None,
            },
        ] {
            tokio::time::timeout(BOUND, crate::ipc::supervisor::send(&client, request))
                .await
                .expect("answered while the send is still open")
                .unwrap();
        }
        assert!(!sending.is_finished());
        release.notify_one();
        tokio::time::timeout(BOUND, sending)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        daemon.abort();
    }

    #[tokio::test]
    async fn a_cancel_and_a_read_are_answered_while_a_send_is_open() {
        others_are_answered_during_a_send(false).await;
    }

    #[tokio::test]
    async fn a_cancel_and_a_read_are_answered_while_a_forwarded_send_is_open() {
        others_are_answered_during_a_send(true).await;
    }
}
