use super::client::*;
use crate::{
    remote::{
        machine_protocol as m,
        terminal_wire::{encode_frame, Metadata},
    },
    scoped_contracts::Epoch,
    terminal::{
        output_hub::TerminalOutputHub,
        paired_daemon::{Descriptor, Proxy},
    },
};
use axum::{
    extract::ws::{Message, WebSocketUpgrade},
    routing::{get, post},
    Json, Router,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn paired_socket_decodes_output_and_fences_input_without_local_pty() {
    socket_fixture(false, false, None).await;
}

#[tokio::test]
async fn native_actor_delivers_controls_and_output_without_local_pty() {
    socket_fixture(true, false, None).await;
}

#[tokio::test]
async fn a23_dropping_connected_proxy_releases_socket_and_hub() {
    socket_fixture(false, true, None).await;
}

#[tokio::test]
async fn spontaneous_eof_retains_native_owner_until_detach() {
    socket_fixture(true, false, Some(false)).await;
}

#[tokio::test]
async fn spontaneous_remote_exit_reaps_native_owner() {
    socket_fixture(true, false, Some(true)).await;
}

async fn socket_fixture(native: bool, drop_connected: bool, spontaneous: Option<bool>) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_owned();
    let (input_tx, input_rx) = tokio::sync::oneshot::channel();
    let input_tx = Arc::new(tokio::sync::Mutex::new(Some(input_tx)));
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let closed_tx = Arc::new(tokio::sync::Mutex::new(Some(closed_tx)));
    let (terminate_tx, terminate_rx) = tokio::sync::oneshot::channel::<()>();
    let terminate_rx = Arc::new(tokio::sync::Mutex::new(Some(terminate_rx)));
    let attaches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gateway = Router::new()
        .route("/api/v1/capabilities", get(|| async { Json(json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["terminalCreateV1","terminalStreamV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})) }))
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"10","endSequence":"10"}})) }))
        .route("/api/v1/terminal/s", get(move |ws: WebSocketUpgrade, headers: axum::http::HeaderMap, uri: axum::http::Uri| {
            let input_tx = input_tx.clone();
            let closed_tx = closed_tx.clone();
            let terminate_rx = terminate_rx.clone();
            let connection = attaches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                assert_eq!(uri.query(), Some(if connection == 0 {
                    "daemonEpoch=1"
                } else {
                    assert_eq!(spontaneous, Some(false));
                    "daemonEpoch=1&afterSequence=11"
                }));
                ws.on_upgrade(move |mut socket| async move {
                    socket.send(Message::Text(json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":80,"rows":24,"startSequence":"10","endSequence":"10","replayGap":null}).to_string().into())).await.unwrap();
                    if connection > 0 {
                        while let Some(message) = socket.recv().await { if matches!(message, Ok(Message::Close(_)) | Err(_)) { break; } }
                        return;
                    }
                    socket.send(Message::Binary(encode_frame(Metadata::Replay { start: Some(10), end: Some(10), gap: None }, b"hello", false).unwrap().into())).await.unwrap();
                    let mut messages = Vec::new();
                    for _ in 0..3 { messages.push(socket.recv().await.unwrap().unwrap()); }
                    socket.send(Message::Binary(encode_frame(Metadata::Output { sequence: 11, gap: None }, b"world", false).unwrap().into())).await.unwrap();
                    input_tx.lock().await.take().unwrap().send(messages).unwrap();
                    if let Some(remote_exit) = spontaneous {
                        terminate_rx.lock().await.take().unwrap().await.unwrap();
                        if remote_exit {
                            socket.send(Message::Text(json!({"type":"exit","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"exit":{"code":0,"signal":null}}).to_string().into())).await.unwrap();
                            while let Some(message) = socket.recv().await { if matches!(message, Ok(Message::Close(_)) | Err(_)) { break; } }
                        }
                    } else {
                        while let Some(message) = socket.recv().await { if matches!(message, Ok(Message::Close(_)) | Err(_)) { break; } }
                    }
                    drop(socket);
                    closed_tx.lock().await.take().unwrap().send(()).unwrap();
                })
            }
        }));
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(path.join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id.clone(),
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(32));
    let mut proxy = Proxy::new(descriptor, hub.clone()).unwrap();
    let mut output = hub
        .subscribe_with_sequence(proxy.id(), None)
        .unwrap()
        .receiver;
    proxy
        .reattach(&MachineClient::new(), &service)
        .await
        .unwrap();
    let terminal = crate::terminal::TerminalService::new(
        Arc::new(crate::terminal::PtyManager::new()),
        hub.clone(),
    );
    let id = proxy.id().to_owned();
    let mut proxy = if native {
        terminal.paired().install(proxy).unwrap();
        let router = crate::daemon::proxy::SessionRouter::new(Arc::new(terminal.clone()));
        assert!(router.is_local_session(&id));
        assert!(terminal.attach_with_sequence(&id, None).is_ok());
        assert!(terminal.write_input(&id, b"unfenced").is_err());
        assert!(terminal
            .write_input_operation(&id, 6, b"wrong".to_vec())
            .unwrap()
            .await
            .is_err());
        terminal
            .write_input_operation(&id, 7, b"input".to_vec())
            .unwrap()
            .await
            .unwrap();
        terminal
            .resize_operation(&id, 7, 100, 40)
            .unwrap()
            .await
            .unwrap();
        terminal.paired().interrupt(&id, 7).unwrap().await.unwrap();
        None
    } else {
        assert!(proxy.write(Epoch(6), b"wrong").await.is_err());
        assert_eq!(
            proxy
                .write(Epoch(7), &vec![0; 64 * 1024 + 1])
                .await
                .unwrap_err()
                .code,
            "PAYLOAD_TOO_LARGE"
        );
        proxy.write(Epoch(7), b"input").await.unwrap();
        proxy.resize(Epoch(7), 100, 40).await.unwrap();
        proxy.interrupt(Epoch(7)).await.unwrap();
        Some(proxy)
    };
    let input = tokio::time::timeout(Duration::from_secs(5), input_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(input[0], Message::Binary(b"input".to_vec().into()));
    for (message, expected) in input[1..].iter().zip([
        json!({"type":"resize","generation":"7","cols":100,"rows":40}),
        json!({"type":"signal","generation":"7","signal":"interrupt"}),
    ]) {
        let Message::Text(text) = message else {
            panic!("expected control");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap(),
            expected
        );
    }
    if let Some(proxy) = proxy.as_mut() {
        proxy.receive().await.unwrap();
    }
    let first = tokio::time::timeout(Duration::from_secs(5), output.recv())
        .await
        .unwrap()
        .unwrap();
    let observed = first.bytes.clone();
    if let Some(proxy) = proxy.as_mut() {
        assert_eq!(first.sequence, 2);
        assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(10)));
        proxy.receive().await.unwrap();
        assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(11)));
        if !drop_connected {
            proxy.detach().await.unwrap();
        }
    } else {
        let live = tokio::time::timeout(Duration::from_secs(5), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&*live.bytes, b"world");
        assert!(live.sequence > first.sequence);
        if spontaneous.is_some() {
            let incarnation = terminal.paired().session_incarnation(&id).unwrap();
            let mut outcome = terminal.paired().subscribe_recovery_outcome(&id).unwrap();
            terminate_tx.send(()).unwrap();
            let expected = if spontaneous == Some(true) {
                "affirmative_exit"
            } else {
                "owner_unavailable"
            };
            tokio::time::timeout(
                Duration::from_secs(5),
                outcome.wait_for(|value| value.state == expected),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(outcome.borrow().incarnation, incarnation);
            assert_eq!(outcome.borrow().daemon_epoch, "1");
            assert_eq!(
                terminal.paired().descriptor(&id).unwrap().after_sequence,
                Some(Epoch(11))
            );
            if spontaneous == Some(true) {
                assert_eq!(outcome.borrow().exit_code, Some(0));
            } else {
                assert!(terminal.paired().contains(&id));
                assert!(hub.has_session(&id));
            }
            let pending = terminal
                .write_input_operation(&id, 7, b"racing".to_vec())
                .unwrap();
            let completed = terminal.paired().completion_probe(&id, pending);
            terminal.paired().detach(&id).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), completed)
                .await
                .unwrap();
        } else {
            terminal.paired().detach(&id).await.unwrap();
        }
        assert!(terminal
            .write_input_operation(&id, 7, b"detached".to_vec())
            .is_err());
        assert!(terminal.list_sessions().is_empty());
        assert!(terminal.pty_manager().list_sessions().is_empty());
    }
    drop(proxy);
    assert_eq!(hub.has_session(&id), spontaneous != Some(true));
    assert!(!hub.transport_owner(&id));
    let reattach_descriptor = Descriptor {
        host_id: host.host_id.clone(),
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    assert!(Proxy::new(reattach_descriptor, hub.clone()).is_ok());
    tokio::time::timeout(Duration::from_secs(5), closed_rx)
        .await
        .unwrap()
        .unwrap();
    relay.shutdown_graceful().await;
    drop(service);
    root.close().unwrap();
    assert!(!path.exists());
    assert_eq!(&*observed, b"hello");
}

#[tokio::test]
async fn native_registry_routes_paired_ids_without_local_fallback() {
    let terminal = crate::terminal::TerminalService::default();
    let descriptor = Descriptor {
        host_id: "host-a".into(),
        generation: Epoch(1),
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "same".into(),
        },
        after_sequence: None,
    };
    let proxy = Proxy::new(descriptor.clone(), terminal.output_hub().clone()).unwrap();
    let id = proxy.id().to_owned();
    let mut other = descriptor;
    other.host_id = "host-b".into();
    let other = Proxy::new(other, terminal.output_hub().clone()).unwrap();
    assert_ne!(id, other.id());
    terminal.paired().install(proxy).unwrap();
    assert!(terminal.list_sessions().contains(&id));
    assert!(terminal.attach_with_sequence(&id, None).is_ok());
    assert!(terminal
        .write_input_operation(&id, 7, b"detached".to_vec())
        .unwrap()
        .await
        .is_err());
    assert!(terminal.close_session(&id).await.is_ok());
    drop(other);
    assert!(!terminal.output_hub().has_session(&id));
    assert!(terminal.pty_manager().list_sessions().is_empty());
    assert!(terminal.list_sessions().is_empty());
}

/// A live stream on the direct route loses its transport: the proxy retires that
/// route epoch and resumes over the relay from its cursor, under a new controller
/// generation, without CreateSession and without resending earlier input.
#[tokio::test]
async fn direct_stream_loss_resumes_over_relay_from_cursor() {
    use super::direct_route::{DirectGuard, GLOBAL_DIRECT_ROUTES};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let bound = Duration::from_secs(10);
    let caps = || async {
        Json(
            json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["terminalCreateV1","terminalStreamV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}}),
        )
    };
    let session = || async {
        Json(
            json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"10","endSequence":"11"}}),
        )
    };
    let attached = |generation: &str| {
        Message::Text(json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":generation,"cols":80,"rows":24,"startSequence":"10","endSequence":"11","replayGap":null}).to_string().into())
    };

    // Relay: must see the retained cursor, and only input written after recovery.
    let relay_attaches = Arc::new(AtomicUsize::new(0));
    let creates = Arc::new(AtomicUsize::new(0));
    let (relay_inputs_tx, relay_inputs_rx) = tokio::sync::oneshot::channel::<Vec<Message>>();
    let relay_inputs_tx = Arc::new(tokio::sync::Mutex::new(Some(relay_inputs_tx)));
    let (attaches, created) = (relay_attaches.clone(), creates.clone());
    let relay_gateway = Router::new()
        .route("/api/v1/capabilities", get(caps))
        .route(
            "/api/v1/sessions",
            post(move || {
                let created = created.clone();
                async move {
                    created.fetch_add(1, SeqCst);
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        )
        .route("/api/v1/sessions/s", get(session))
        .route(
            "/api/v1/terminal/s",
            get(move |ws: WebSocketUpgrade, uri: axum::http::Uri| {
                let attaches = attaches.clone();
                let relay_inputs_tx = relay_inputs_tx.clone();
                async move {
                    attaches.fetch_add(1, SeqCst);
                    assert_eq!(uri.query(), Some("daemonEpoch=1&afterSequence=11"));
                    ws.on_upgrade(move |mut socket| async move {
                        socket.send(attached("8")).await.unwrap();
                        socket
                            .send(Message::Binary(
                                encode_frame(
                                    Metadata::Replay {
                                        start: Some(12),
                                        end: Some(12),
                                        gap: None,
                                    },
                                    b"relay",
                                    false,
                                )
                                .unwrap()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        let mut inputs = Vec::new();
                        while let Some(Ok(message)) = socket.recv().await {
                            match message {
                                Message::Close(_) => break,
                                Message::Binary(_) => inputs.push(message),
                                _ => {}
                            }
                        }
                        relay_inputs_tx
                            .lock()
                            .await
                            .take()
                            .unwrap()
                            .send(inputs)
                            .unwrap();
                    })
                }
            }),
        );
    let relay = super::test_e2e_relay::MockE2eRelay::spawn_with_relay_delay(
        "a",
        relay_gateway,
        Duration::from_millis(25),
    )
    .await;

    // Direct adapter: one stream that takes one input, emits sequence 11, then waits until the
    // test tears down the direct adapter (abrupt link loss, no Close frame).
    let (direct_input_tx, direct_input_rx) = tokio::sync::oneshot::channel::<Message>();
    let direct_input_tx = Arc::new(tokio::sync::Mutex::new(Some(direct_input_tx)));
    let direct_router = Router::new()
        .route("/api/v1/capabilities", get(caps))
        .route("/api/v1/sessions/s", get(session))
        .route(
            "/api/v1/terminal/s",
            get(move |ws: WebSocketUpgrade| {
                let direct_input_tx = direct_input_tx.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        socket.send(attached("7")).await.unwrap();
                        socket
                            .send(Message::Binary(
                                encode_frame(
                                    Metadata::Replay {
                                        start: Some(10),
                                        end: Some(10),
                                        gap: None,
                                    },
                                    b"hello",
                                    false,
                                )
                                .unwrap()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        let input = socket.recv().await.unwrap().unwrap();
                        socket
                            .send(Message::Binary(
                                encode_frame(
                                    Metadata::Output {
                                        sequence: 11,
                                        gap: None,
                                    },
                                    b"direct",
                                    false,
                                )
                                .unwrap()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        direct_input_tx
                            .lock()
                            .await
                            .take()
                            .unwrap()
                            .send(input)
                            .unwrap();
                        // Keep the inner socket open until the direct tunnel itself is torn down.
                        std::future::pending::<()>().await;
                    })
                }
            }),
        );
    let direct = relay.spawn_direct(direct_router).await;
    let direct_origin = direct.origin.clone();

    let root = tempfile::tempdir().unwrap();
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    let route_epoch = GLOBAL_DIRECT_ROUTES
        .begin_attempt(&host.host_id, std::time::Instant::now())
        .unwrap();
    assert!(GLOBAL_DIRECT_ROUTES.publish(
        &host.host_id,
        route_epoch,
        direct_origin,
        DirectGuard::default()
    ));

    let descriptor = Descriptor {
        host_id: host.host_id.clone(),
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(32));
    let mut proxy = Proxy::new(descriptor, hub.clone()).unwrap();
    let mut output = hub
        .subscribe_with_sequence(proxy.id(), None)
        .unwrap()
        .receiver;
    tokio::time::timeout(bound, proxy.reattach(&MachineClient::new(), &service))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proxy.controller(), Some(Epoch(7)));
    proxy.write(Epoch(7), b"input").await.unwrap();
    assert_eq!(
        tokio::time::timeout(bound, direct_input_rx)
            .await
            .unwrap()
            .unwrap(),
        Message::Binary(b"input".to_vec().into())
    );
    for _ in 0..2 {
        tokio::time::timeout(bound, proxy.receive())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(11)));

    // Abrupt direct-link loss: tear down the direct adapter with no Close frame.
    direct.shutdown().await;

    assert_eq!(
        tokio::time::timeout(bound, proxy.receive())
            .await
            .unwrap()
            .unwrap_err()
            .code,
        "HOST_UNAVAILABLE"
    );
    assert_eq!(proxy.controller(), None);
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(11)));
    tokio::time::timeout(bound, proxy.recover())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proxy.controller(), Some(Epoch(8)));
    assert_eq!(GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id), None);
    assert_eq!(
        proxy.write(Epoch(7), b"stale").await.unwrap_err().code,
        "STALE_GENERATION"
    );
    tokio::time::timeout(bound, proxy.receive())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(12)));
    proxy.write(Epoch(8), b"after").await.unwrap();
    proxy.detach().await.unwrap();

    // The hub kept one continuous stream: its cursor was not reset by the reattach.
    let mut seen = Vec::new();
    for _ in 0..3 {
        let chunk = tokio::time::timeout(bound, output.recv())
            .await
            .unwrap()
            .unwrap();
        seen.push((chunk.sequence, chunk.bytes.to_vec()));
    }
    assert!(seen.windows(2).all(|pair| pair[1].0 > pair[0].0));
    assert_eq!(
        seen.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>(),
        vec![b"hello".to_vec(), b"direct".to_vec(), b"relay".to_vec()]
    );

    let relay_inputs = tokio::time::timeout(bound, relay_inputs_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        relay_inputs,
        vec![Message::Binary(b"after".to_vec().into())]
    );
    assert_eq!(relay_attaches.load(SeqCst), 1);
    assert_eq!(creates.load(SeqCst), 0);
    GLOBAL_DIRECT_ROUTES.reset(&host.host_id);
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

#[tokio::test]
async fn deferred_history_waits_for_a_request_and_rebuilds_the_pane_after_live_output() {
    use std::sync::atomic::Ordering::SeqCst;
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let root = tempfile::tempdir().unwrap();
    let gateway = Router::new()
        .route("/api/v1/capabilities", get(|| async { Json(json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["terminalCreateV1","terminalStreamV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})) }))
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"1","endSequence":"10"}})) }))
        .route("/api/v1/terminal/s", get(|ws: WebSocketUpgrade| async move {
            ws.on_upgrade(|mut socket| async move {
                socket.send(Message::Text(json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":80,"rows":24,"startSequence":"1","endSequence":"10","replayGap":{"requestedAfterSequence":"0","availableFromSequence":"10"},"deferredHistory":true}).to_string().into())).await.unwrap();
                let gap = crate::remote::terminal_wire::ReplayGap { requested_after_sequence: 0, available_from_sequence: 10 };
                for (metadata, bytes) in [
                    (Metadata::Replay { start: Some(1), end: Some(10), gap: Some(gap) }, b"TAIL".as_slice()),
                    (Metadata::Output { sequence: 11, gap: None }, b"live\x1b[c"),
                ] {
                    socket.send(Message::Binary(encode_frame(metadata, bytes, false).unwrap().into())).await.unwrap();
                }
                let Some(Ok(Message::Text(request))) = socket.recv().await else {
                    panic!("expected the history request");
                };
                assert!(ASKED.load(SeqCst), "history was requested before anyone needed it");
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&request).unwrap(),
                    json!({"type":"historyBackfill","generation":"7"})
                );
                for (metadata, bytes) in [
                    (Metadata::History { start: Some(1), end: Some(10), last: false }, b"older-".as_slice()),
                    (Metadata::History { start: Some(1), end: Some(10), last: true }, b"rest"),
                ] {
                    socket.send(Message::Binary(encode_frame(metadata, bytes, false).unwrap().into())).await.unwrap();
                }
                while let Some(message) = socket.recv().await { if matches!(message, Ok(Message::Close(_)) | Err(_)) { break; } }
            })
        }));
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let hub = Arc::new(TerminalOutputHub::new(4096));
    let mut proxy = Proxy::new(
        Descriptor {
            host_id: host.host_id.clone(),
            generation: host.generation,
            target: m::RemoteTerminalTarget {
                machine_id: "a".into(),
                daemon_epoch: Epoch(1),
                session_id: "s".into(),
            },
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
        .reattach(&MachineClient::new(), &service)
        .await
        .unwrap();
    for received in 0..4 {
        if received == 2 {
            ASKED.store(true, SeqCst);
            proxy.load_history().await.unwrap();
            // A second ask while the first is on its way sends nothing.
            proxy.load_history().await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), proxy.receive())
            .await
            .unwrap()
            .unwrap();
    }
    let mut published = Vec::new();
    while let Ok(chunk) = output.try_recv() {
        published.extend_from_slice(&chunk.bytes);
    }
    let marker = crate::terminal::paired_daemon::HISTORY_REBUILT;
    assert!(published.ends_with(marker));
    published.truncate(published.len() - marker.len());
    let find = |needle: &[u8]| {
        published
            .windows(needle.len())
            .position(|window| window == needle)
    };
    let tail = find(b"\x1bcTAIL").expect("the tail renders first, after a reset");
    let live = find(b"live\x1b[c").expect("live output renders as it arrives");
    // The rebuild resets again and replays history then live output, cleaned like any replay.
    let rebuild = find(b"\x1bcolder-restlive").expect("the pane is rebuilt from the history");
    assert!(tail < live && live < rebuild);
    assert!(published.ends_with(b"\x1bcolder-restlive"));
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(11)));
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

#[tokio::test]
async fn deferred_history_loads_after_a_reconnect_and_a_failed_try_keeps_the_stream() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let attaches = Arc::new(AtomicUsize::new(0));
    let (cursors_tx, mut cursors) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let gateway = terminal_gateway(get(
        move |axum::extract::RawQuery(query): axum::extract::RawQuery, ws: WebSocketUpgrade| {
            let connection = attaches.fetch_add(1, SeqCst);
            let continued = query.is_some_and(|query| query.contains("afterSequence=10"));
            cursors_tx.send(continued).unwrap();
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    if connection == 2 {
                        let refusal = json!({"type":"error","code":"HOST_BUSY"}).to_string();
                        socket.send(Message::Text(refusal.into())).await.unwrap();
                        return;
                    }
                    let attached = json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":(7 + connection).to_string(),"cols":80,"rows":24,"startSequence":"1","endSequence":"10","replayGap":null,"deferredHistory":connection != 1});
                    socket.send(Message::Text(attached.to_string().into())).await.unwrap();
                    let output = |metadata, bytes: &[u8]| {
                        Message::Binary(encode_frame(metadata, bytes, false).unwrap().into())
                    };
                    if connection == 1 {
                        // Output only after the client typed, which is after its failed try.
                        let typed = socket.recv().await;
                        assert!(matches!(typed, Some(Ok(Message::Binary(_)))));
                        let more = Metadata::Output { sequence: 11, gap: None };
                        socket.send(output(more, b"MORE")).await.unwrap();
                    } else {
                        let end = if connection == 0 { 10 } else { 11 };
                        let tail = Metadata::Replay { start: Some(1), end: Some(end), gap: None };
                        socket.send(output(tail, b"TAIL")).await.unwrap();
                    }
                    if connection == 0 {
                        return;
                    }
                    while let Some(Ok(message)) = socket.recv().await {
                        if matches!(&message, Message::Text(text) if text.contains("historyBackfill")) {
                            let history = Metadata::History { start: Some(1), end: Some(11), last: true };
                            socket.send(output(history, b"OLDER")).await.unwrap();
                        }
                    }
                })
            }
        },
    ));
    let root = tempfile::tempdir().unwrap();
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(4096));
    let mut proxy = Proxy::new(descriptor, hub.clone()).unwrap();
    let mut output = hub
        .subscribe_with_sequence(proxy.id(), None)
        .unwrap()
        .receiver;
    let client = MachineClient::new();
    let bound = Duration::from_secs(5);

    proxy.reattach(&client, &service).await.unwrap();
    let tail = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
    tail.unwrap();
    let lost = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
    assert!(lost.is_err());
    proxy.reattach(&client, &service).await.unwrap();

    assert_eq!(proxy.load_history().await.unwrap_err().code, "HOST_BUSY");
    assert_eq!(proxy.controller(), Some(Epoch(8)));
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(10)));
    proxy.write(Epoch(8), b"x").await.unwrap();
    let more = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
    more.unwrap();
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(11)));

    proxy.load_history().await.unwrap();
    for _ in 0..2 {
        let frame = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
        frame.unwrap();
    }
    let mut published = Vec::new();
    while let Ok(chunk) = output.try_recv() {
        published.extend_from_slice(&chunk.bytes);
    }
    let marker = crate::terminal::paired_daemon::HISTORY_REBUILT;
    let expected = [b"TAILMORE\x1bcTAIL", marker, b"\x1bcOLDER", marker].concat();
    assert_eq!(published, expected);
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(11)));
    // Everything is here: another request must not attach again.
    proxy.load_history().await.unwrap();
    let mut continued = Vec::new();
    while let Ok(cursor) = cursors.try_recv() {
        continued.push(cursor);
    }
    assert_eq!(continued, [false, true, false, false]);
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

#[tokio::test]
async fn history_asked_for_while_disconnected_arrives_with_the_next_attach() {
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
    let gateway = terminal_gateway(get(
        move |axum::extract::RawQuery(query): axum::extract::RawQuery, ws: WebSocketUpgrade| {
            asked_tx.send(query).unwrap();
            let first = asked_tx.clone();
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    let attached = json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":80,"rows":24,"startSequence":"1","endSequence":"10","replayGap":null,"deferredHistory":true});
                    socket.send(Message::Text(attached.to_string().into())).await.unwrap();
                    let tail = Metadata::Replay { start: Some(1), end: Some(10), gap: None };
                    let tail = encode_frame(tail, b"TAIL", false).unwrap();
                    socket.send(Message::Binary(tail.into())).await.unwrap();
                    // The first socket is dropped by the client; the second one asks at once.
                    while let Some(Ok(message)) = socket.recv().await {
                        if let Message::Text(text) = message {
                            first.send(Some(text.to_string())).unwrap();
                        }
                    }
                })
            }
        },
    ));
    let root = tempfile::tempdir().unwrap();
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let mut proxy = Proxy::new(descriptor, Arc::new(TerminalOutputHub::new(4096))).unwrap();
    let client = MachineClient::new();
    let bound = Duration::from_secs(5);
    proxy.reattach(&client, &service).await.unwrap();
    let tail = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
    tail.unwrap();
    proxy.mark_disconnected();
    proxy.load_history().await.unwrap();
    proxy.reattach(&client, &service).await.unwrap();

    asked.recv().await.unwrap();
    let query = tokio::time::timeout(bound, asked.recv()).await.unwrap();
    assert!(!query.unwrap().unwrap().contains("afterSequence"));
    let request = tokio::time::timeout(bound, asked.recv()).await.unwrap();
    let request: serde_json::Value = serde_json::from_str(&request.unwrap().unwrap()).unwrap();
    assert_eq!(request, json!({"type":"historyBackfill","generation":"7"}));
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

#[tokio::test]
async fn unrequested_live_output_past_limit_drops_deferred_backfill_without_downloading_history() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let backfill_requests = Arc::new(AtomicUsize::new(0));
    let seen_requests = Arc::clone(&backfill_requests);
    let root = tempfile::tempdir().unwrap();
    let gateway = Router::new()
        .route("/api/v1/capabilities", get(|| async { Json(json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["terminalCreateV1","terminalStreamV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})) }))
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"1","endSequence":"10"}})) }))
        .route("/api/v1/terminal/s", get(move |ws: WebSocketUpgrade| {
            let seen_requests = Arc::clone(&seen_requests);
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    socket.send(Message::Text(json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":80,"rows":24,"startSequence":"1","endSequence":"10","replayGap":{"requestedAfterSequence":"0","availableFromSequence":"10"},"deferredHistory":true}).to_string().into())).await.unwrap();
                    let gap = crate::remote::terminal_wire::ReplayGap { requested_after_sequence: 0, available_from_sequence: 10 };
                    socket.send(Message::Binary(encode_frame(Metadata::Replay { start: Some(1), end: Some(10), gap: Some(gap) }, b"TAIL", false).unwrap().into())).await.unwrap();
                    // Stream > 4 MiB of live output (66 * 64 KiB) without any load_history call.
                    let chunk = vec![b'x'; 64 * 1024];
                    for seq in 11u64..77 {
                        socket.send(Message::Binary(encode_frame(Metadata::Output { sequence: seq, gap: None }, &chunk, false).unwrap().into())).await.unwrap();
                    }
                    // Wait briefly for any unexpected client historyBackfill control frame.
                    while let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_millis(150), socket.recv()).await {
                        if let Message::Text(text) = message {
                            if text.contains("historyBackfill") {
                                seen_requests.fetch_add(1, SeqCst);
                            }
                        }
                    }
                })
            }
        }));
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(4096));
    let mut proxy = Proxy::new(descriptor, hub).unwrap();
    proxy
        .reattach(&MachineClient::new(), &service)
        .await
        .unwrap();
    for _ in 0..67 {
        tokio::time::timeout(Duration::from_secs(5), proxy.receive())
            .await
            .unwrap()
            .unwrap();
    }
    // Calling load_history after the unrequested backfill was dropped is a no-op and sends nothing.
    proxy.load_history().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        backfill_requests.load(SeqCst),
        0,
        "unrequested live output past 4 MiB must never auto-download deferred history"
    );
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

/// A paired host `a` whose session `s` answers terminal sockets with `terminal`.
fn terminal_gateway(terminal: axum::routing::MethodRouter) -> Router {
    Router::new()
        .route("/api/v1/capabilities", get(|| async { Json(json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["terminalCreateV1","terminalStreamV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})) }))
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"1","endSequence":"10"}})) }))
        .route("/api/v1/terminal/s", terminal)
}

#[tokio::test]
async fn a_reattach_marks_the_remembered_size_only_for_a_host_that_reads_the_mark() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let attaches = Arc::new(AtomicUsize::new(0));
    let (resizes_tx, mut resizes) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let gateway = terminal_gateway(get(move |ws: WebSocketUpgrade| {
        let connection = attaches.fetch_add(1, SeqCst);
        let resizes_tx = resizes_tx.clone();
        async move {
            ws.on_upgrade(move |mut socket| async move {
                let mut attached = json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":80,"rows":24,"startSequence":"1","endSequence":"1","replayGap":null});
                // The host is replaced by an older one before the last attach.
                if connection < 2 {
                    attached["reattachResize"] = true.into();
                }
                socket.send(Message::Text(attached.to_string().into())).await.unwrap();
                while let Some(Ok(message)) = socket.recv().await {
                    if let Message::Text(text) = message {
                        resizes_tx.send(serde_json::from_str(&text).unwrap()).unwrap();
                    }
                }
            })
        }
    }));
    let root = tempfile::tempdir().unwrap();
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(4096));
    let mut proxy = Proxy::new(descriptor, hub).unwrap();
    let client = MachineClient::new();
    let plain = json!({"type":"resize","generation":"7","cols":100,"rows":40});
    let mut marked = plain.clone();
    marked["reattach"] = true.into();
    // The user's own resize, the reattach, and the reattach to the older host.
    for (attach, expected) in [&plain, &marked, &plain].into_iter().enumerate() {
        proxy.reattach(&client, &service).await.unwrap();
        if attach == 0 {
            proxy.resize(Epoch(7), 100, 40).await.unwrap();
        }
        let resize = tokio::time::timeout(Duration::from_secs(5), resizes.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&resize, expected);
    }
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

#[tokio::test]
async fn rapid_consecutive_stream_drops_back_off_exponentially_until_stream_stabilizes() {
    let root = tempfile::tempdir().unwrap();
    let gateway = Router::new()
        .route("/api/v1/capabilities", get(|| async { Json(json!({"apiVersion":1,"machineId":"a","daemonEpoch":"1","platform":"linux","accessScope":"machine","permission":"control","capabilities":["terminalCreateV1","terminalStreamV1"],"limits":{"directoryEntries":1000,"terminalSessions":64}})) }))
        .route("/api/v1/sessions/s", get(|| async { Json(json!({"status":"running","session":{"target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"workspaceId":"w","worktree":null,"cwd":"/fixture","cols":80,"rows":24,"running":true,"providerSession":null,"startSequence":"1","endSequence":"1"}})) }))
        .route("/api/v1/terminal/s", get(|ws: WebSocketUpgrade| async move {
            ws.on_upgrade(|mut socket| async move {
                socket.send(Message::Text(json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":80,"rows":24,"startSequence":"1","endSequence":"1","replayGap":null,"deferredHistory":false}).to_string().into())).await.unwrap();
                socket.send(Message::Text(json!({
                    "type": "terminalOutcome",
                    "target": {"sessionId": "s", "backendSessionId": "s", "daemonEpoch": "1"},
                    "incarnation": "a:1",
                    "generation": "7",
                    "state": "blocked",
                    "blockedReason": "SESSION_OWNERSHIP_CHANGED",
                    "exitCode": null
                }).to_string().into())).await.unwrap();
                let _ = socket.send(Message::Close(None)).await;
            })
        }));
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(4096));
    let mut proxy = Proxy::new(descriptor, hub).unwrap();
    proxy.set_recovery(service.clone());

    let mut observed_delays = Vec::new();
    for _ in 0..4 {
        proxy.recover().await.unwrap();
        let failure = proxy.receive().await.unwrap_err();
        assert_eq!(failure.code, "SESSION_OWNERSHIP_CHANGED");
        proxy.recovery_failed(&failure);
        observed_delays.push(proxy.recovery_delay());
    }
    assert_eq!(
        observed_delays,
        vec![
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
        ],
        "rapid consecutive drops must escalate backoff instead of looping at 500ms"
    );
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

/// A host that caught this client up after an output flood dropped what the pane held, so the
/// older history can be asked for again.
#[tokio::test]
async fn a_live_catch_up_leaves_the_older_history_loadable() {
    older_history_after_a_catch_up(1).await;
}

/// The pane had the output up to 10 when it fell behind, so what the owner no longer has is missing.
#[tokio::test]
async fn older_history_that_does_not_reach_back_far_enough_keeps_the_notice() {
    older_history_after_a_catch_up(20).await;
}

async fn older_history_after_a_catch_up(oldest: u64) {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let attaches = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&attaches);
    let gateway = terminal_gateway(get(move |ws: WebSocketUpgrade| {
        let connection = served.fetch_add(1, SeqCst);
        async move {
            ws.on_upgrade(move |mut socket| async move {
                let output = |metadata, bytes: &[u8]| {
                    Message::Binary(encode_frame(metadata, bytes, false).unwrap().into())
                };
                let attached = json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":(7 + connection).to_string(),"cols":80,"rows":24,"startSequence":"1","endSequence":"10","replayGap":null,"deferredHistory":connection == 1});
                socket.send(Message::Text(attached.to_string().into())).await.unwrap();
                if connection == 0 {
                    let gap = crate::remote::terminal_wire::ReplayGap { requested_after_sequence: 10, available_from_sequence: 40 };
                    let first = Metadata::Replay { start: Some(1), end: Some(10), gap: None };
                    socket.send(output(first, b"FIRST")).await.unwrap();
                    let caught_up = Metadata::Output { sequence: 50, gap: Some(gap) };
                    socket.send(output(caught_up, &[b'N'; 100 * 1024])).await.unwrap();
                } else {
                    // The owner no longer holds the start, so its replay carries a gap as well.
                    let gap = crate::remote::terminal_wire::ReplayGap { requested_after_sequence: 0, available_from_sequence: 40 };
                    let tail = Metadata::Replay { start: Some(40), end: Some(50), gap: Some(gap) };
                    socket.send(output(tail, b"NEWEST")).await.unwrap();
                }
                while let Some(Ok(message)) = socket.recv().await {
                    if matches!(&message, Message::Text(text) if text.contains("historyBackfill")) {
                        let history = Metadata::History { start: Some(oldest), end: Some(50), last: true };
                        socket.send(output(history, b"FIRST-IMAGES-NEWEST")).await.unwrap();
                    }
                }
            })
        }
    }));
    let root = tempfile::tempdir().unwrap();
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(4096));
    let mut proxy = Proxy::new(descriptor, hub.clone()).unwrap();
    let mut output = hub
        .subscribe_with_sequence(proxy.id(), None)
        .unwrap()
        .receiver;
    let bound = Duration::from_secs(5);
    proxy
        .reattach(&MachineClient::new(), &service)
        .await
        .unwrap();
    for _ in 0..2 {
        let frame = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
        frame.unwrap();
    }
    assert_eq!(proxy.descriptor().after_sequence, Some(Epoch(50)));
    proxy.load_history().await.unwrap();
    for _ in 0..2 {
        let frame = tokio::time::timeout(bound, proxy.receive()).await.unwrap();
        frame.unwrap();
    }
    assert_eq!(attaches.load(SeqCst), 2);
    let mut published = Vec::new();
    while let Ok(chunk) = output.try_recv() {
        // A frame published whole would empty the recovery ring.
        assert!(chunk.bytes.len() <= 64 * 1024);
        published.extend_from_slice(&chunk.bytes);
    }
    // The catch-up resets the pane, so the notice that output was missed follows the reset.
    let text = String::from_utf8_lossy(&published);
    let notice = text
        .find(crate::terminal::screen_mirror::GAP_SEAM_TEXT)
        .expect("the pane says that output was missed");
    let reset = text.find("\x1bc").expect("the catch-up resets the pane");
    assert!(text.find("FIRST").unwrap() < reset && reset < notice);
    assert!(notice < text.find("NNNN").unwrap());
    // Attaching from the start replays everything there is: no notice after its reset.
    assert!(text.contains("\x1bcNEWEST"));
    let marker = crate::terminal::paired_daemon::HISTORY_REBUILT;
    let notice = if oldest > 11 {
        crate::terminal::output_hub::notice_above()
    } else {
        Vec::new()
    };
    let rebuilt = [&b"\x1bc"[..], &notice, b"FIRST-IMAGES-NEWEST", marker].concat();
    assert!(published.ends_with(&rebuilt));
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}

/// A pane of `size` after one attach per entry of `replays`: the owner's size, where its replay
/// ends, and its bytes.
struct Replayed {
    published: Vec<u8>,
    /// What the next pane that attaches from the start is sent.
    later: String,
    /// Whether a pane that returns with what came before the last replay starts over.
    returning_starts_over: bool,
    /// Whether scrolling up past the top asks the owner for more.
    asks_for_history: bool,
}

async fn replayed(replays: Vec<((u16, u16), u64, String)>, size: (u16, u16)) -> Replayed {
    replayed_from(replays, size, &[]).await
}

/// `sent` says per replay where it starts, or that the owner holds older output back, and whether it
/// does not continue what the pane holds; one without an entry starts at its end and continues it.
async fn replayed_from(
    replays: Vec<((u16, u16), u64, String)>,
    size: (u16, u16),
    sent: &[(Option<u64>, bool)],
) -> Replayed {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let attaches = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&attaches);
    let count = replays.len();
    let replays = Arc::new(replays);
    let sent = Arc::new(sent.to_vec());
    let gateway = terminal_gateway(get(move |ws: WebSocketUpgrade| {
        let connection = served.fetch_add(1, SeqCst).min(count - 1);
        let (replays, sent) = (Arc::clone(&replays), Arc::clone(&sent));
        async move {
            ws.on_upgrade(move |mut socket| async move {
                let ((cols, rows), end, replay) = &replays[connection];
                let (start, is_cut) = sent.get(connection).copied().unwrap_or((Some(*end), false));
                let attached = json!({"type":"attached","target":{"machineId":"a","daemonEpoch":"1","sessionId":"s"},"generation":"7","cols":cols,"rows":rows,"startSequence":"1","endSequence":end.to_string(),"replayGap":null,"deferredHistory":start.is_none()});
                socket.send(Message::Text(attached.to_string().into())).await.unwrap();
                let gap = is_cut.then(|| crate::remote::terminal_wire::ReplayGap { requested_after_sequence: replays[connection - 1].1, available_from_sequence: *end });
                let metadata = Metadata::Replay { start: start.or(Some(*end)), end: Some(*end), gap };
                let frame = encode_frame(metadata, replay.as_bytes(), false).unwrap();
                socket.send(Message::Binary(frame.into())).await.unwrap();
                while let Some(Ok(_)) = socket.recv().await {}
            })
        }
    }));
    let root = tempfile::tempdir().unwrap();
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let hub = Arc::new(TerminalOutputHub::new(64 * 1024));
    let mut proxy = Proxy::new(descriptor, hub.clone()).unwrap();
    let mut output = hub
        .subscribe_with_sequence(proxy.id(), None)
        .unwrap()
        .receiver;
    proxy.remember_geometry(size.0, size.1);
    let mut published = Vec::new();
    let (mut held, mut last) = (0, 0);
    for _ in 0..count {
        held = last;
        proxy
            .reattach(&MachineClient::new(), &service)
            .await
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), proxy.receive());
        frame.await.unwrap().unwrap();
        while let Ok(chunk) = output.try_recv() {
            published.extend_from_slice(&chunk.bytes);
            last = chunk.sequence;
        }
    }
    let later = hub.subscribe_with_sequence(proxy.id(), None).unwrap();
    let later = String::from_utf8(later.snapshot.history).unwrap();
    let returning = hub.subscribe_with_sequence(proxy.id(), Some(held)).unwrap();
    let returning_starts_over = returning.snapshot.gap.is_some();
    proxy.load_history().await.unwrap();
    let asks_for_history = attaches.load(SeqCst) > count;
    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
    Replayed {
        published,
        later,
        returning_starts_over,
        asks_for_history,
    }
}

fn shown_at(cols: u16, rows: u16, bytes: &[u8]) -> String {
    let mut pane = crate::terminal::screen_mirror::ScreenMirror::new(cols, rows).unwrap();
    pane.feed(bytes);
    pane.visible_rows().unwrap().into_screen().text
}

/// What ran while a narrower device controlled the terminal is replayed at that device's size:
/// bash starts a redraw one row up where its prompt takes two rows, which at this pane's width is
/// the output above the prompt.
#[tokio::test]
async fn output_written_for_another_size_keeps_its_rows_in_this_pane() {
    const PROMPT: &str = "root@ab8b19fe38c1:~/project/.ferryx-worktrees/project/third# ";
    let first = format!("{PROMPT}echo first\r\nfirst\r\n{PROMPT}");
    let second = format!(
        "\r\x1b[K\r{PROMPT}echo second\r\nsecond\r\n{PROMPT}\r\x1b[K\r\x1b[A\x1b[K\r{PROMPT}"
    );
    let pane = replayed(vec![((62, 40), 1, first), ((45, 20), 2, second)], (62, 40)).await;
    // A pane that attaches later reads the same screen.
    for bytes in [pane.published.as_slice(), pane.later.as_bytes()] {
        let shown = shown_at(62, 40, bytes);
        for word in ["first", "second"] {
            assert!(
                shown.lines().any(|line| line.trim_end() == word),
                "{word} is missing: {shown}"
            );
        }
    }
    assert!(pane.returning_starts_over);
    assert!(pane.asks_for_history, "the rendered screen is short");
    let marker = crate::terminal::paired_daemon::HISTORY_REBUILT;
    assert!(pane.published.ends_with(marker));
}

/// "Use here" is a bar in the pane, so the size the daemon remembers and the terminal's own can
/// differ by its rows when the replay arrives.
#[tokio::test]
async fn a_takeover_keeps_its_rows_in_a_pane_shorter_than_remembered() {
    let replay = "$ run\r\nfirst\r\n\r\n\r\n\r\n$ ".to_owned();
    let pane = replayed(vec![((55, 50), 1, replay)], (124, 49)).await;
    let redraw = b"\r\x1b[K\r$ ";
    let shown = shown_at(124, 35, &[pane.published.as_slice(), redraw].concat());
    assert_eq!(shown.trim_end(), "$ run\nfirst\n\n\n\n$", "{shown}");
}

/// The owner replaced what the pane holds with all it has; a reader who scrolled up stays there.
#[tokio::test]
async fn a_replay_that_replaces_the_pane_puts_the_reader_back() {
    for owner in [(62, 40), (45, 20)] {
        let replays = vec![
            ((62, 40), 1, "first\r\n".into()),
            (owner, 2, "\x1bcfirst\r\nsecond\r\n".into()),
        ];
        let pane = replayed(replays, (62, 40)).await;
        let marker = crate::terminal::paired_daemon::HISTORY_REBUILT;
        assert!(pane.published.ends_with(marker));
        assert!(!pane.asks_for_history, "the owner has sent all it has");
    }
}

/// Output that went missing in one cut stays missing after the next one, though what the owner
/// retains continues what the pane showed by then.
#[tokio::test]
async fn a_second_cut_does_not_forget_what_the_first_one_lost() {
    let replays = vec![
        ((62, 40), 1, "first\r\n".into()),
        ((62, 40), 9, "fifth\r\n".into()),
        ((62, 40), 20, "fifth\r\nlast\r\n".into()),
    ];
    let sent = [(None, false), (Some(5), true), (Some(5), true)];
    let pane = replayed_from(replays, (62, 40), &sent).await;
    let published = String::from_utf8(pane.published).unwrap();
    let kept = published.rsplit("\x1bc").next().unwrap();
    assert!(kept.contains("fifth\r\nlast"), "{kept:?}");
    let notice = crate::terminal::screen_mirror::GAP_SEAM_TEXT;
    assert!(kept.contains(notice), "{kept:?}");
}

/// Output went missing twice, and a later replay reaches back to the second gap only.
#[tokio::test]
async fn a_replay_that_fills_the_later_gap_does_not_hide_the_earlier_one() {
    let replays = vec![
        ((62, 40), 9, "first\r\n".into()),
        ((62, 40), 16, "second\r\n".into()),
        ((62, 40), 21, "third\r\n".into()),
        ((62, 40), 30, "last\r\n".into()),
    ];
    let sent = [
        (None, false),
        (Some(15), true),
        (Some(20), true),
        (Some(12), true),
    ];
    let pane = replayed_from(replays, (62, 40), &sent).await;
    let published = String::from_utf8(pane.published).unwrap();
    let kept = published.rsplit("\x1bc").next().unwrap();
    assert!(kept.contains("last"), "{kept:?}");
    let notice = crate::terminal::screen_mirror::GAP_SEAM_TEXT;
    assert!(kept.contains(notice), "{kept:?}");
}

/// What the owner retains takes the place of all the pane holds, which may reach back further:
/// because the ring no longer continues the pane, or because it ran at several sizes meanwhile.
#[tokio::test]
async fn a_pane_is_told_of_missing_output_only_when_some_is_missing() {
    let cases = [1, 2, 3].map(|oldest| (oldest, oldest > 1));
    for ((oldest, is_missing), is_cut) in
        cases.iter().flat_map(|case| [(case, true), (case, false)])
    {
        let reset = if is_cut { "" } else { "\x1bc" };
        let replays = vec![
            ((62, 40), 1, "first\r\n".into()),
            ((62, 40), 9, format!("{reset}first\r\nsecond\r\n")),
        ];
        let sent = [(Some(1), false), (Some(*oldest), is_cut)];
        let pane = replayed_from(replays, (62, 40), &sent).await;
        let shown = shown_at(62, 40, &pane.published);
        assert!(shown.trim_end().ends_with("first\nsecond"), "{shown}");
        // The pane starts over at the last reset, which erases any notice written before it.
        let published = String::from_utf8(pane.published).unwrap();
        let kept = published.rsplit("\x1bc").next().unwrap();
        let notice = crate::terminal::screen_mirror::GAP_SEAM_TEXT;
        assert_eq!(
            kept.contains(notice),
            *is_missing,
            "from {oldest}, cut {is_cut}: {kept:?}"
        );
    }
}

/// Taking a terminal back from a narrow phone (45 cols) to a wide paired desktop (150 cols)
/// reflows the wrapped long prompt before readline's post-SIGWINCH redraw lands, so paired B's
/// screen text matches owner A's and never doubles the prompt or shifts blank rows.
#[tokio::test]
async fn takeback_after_phone_narrow_prompt_matches_owners_screen() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    const PROMPT: &str = "root@host:~/project/.ferryx-worktrees/project/fifth# ";
    let redraws = [
        format!("\r\x1b[K\r{PROMPT}"),
        format!("\r\x1b[K\r\x1b[A\x1b[K\r{PROMPT}"),
    ];
    for redraw in redraws {
        let owner_hub = Arc::new(TerminalOutputHub::new(64 * 1024));
        let _owner_rx = owner_hub.register_session("s");
        owner_hub.record_initial_size("s", 150, 40);
        owner_hub.publish("s", format!("{PROMPT}echo before\r\nbefore\r\n{PROMPT}"));

        let attaches = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&attaches);
        let owner_for_ws = Arc::clone(&owner_hub);
        let redraw_for_ws = redraw.clone();
        let gateway = terminal_gateway(get(move |ws: WebSocketUpgrade, uri: axum::http::Uri| {
            let connection = served.fetch_add(1, SeqCst);
            let owner_hub = Arc::clone(&owner_for_ws);
            let redraw = redraw_for_ws.clone();
            let after = uri.query().and_then(|q| {
                q.split('&')
                    .find_map(|pair| pair.strip_prefix("afterSequence="))
                    .and_then(|value| value.parse::<u64>().ok())
            });
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    let attachment = owner_hub.subscribe_machine("s", after).unwrap().unwrap();
                    let (attached_cols, attached_rows) = attachment
                        .history_ranges
                        .last()
                        .and_then(|range| range.cols.zip(range.rows))
                        .or_else(|| owner_hub.current_geometry("s"))
                        .unwrap_or((150, 40));
                    if connection == 1 {
                        assert_eq!((attached_cols, attached_rows), (45, 20));
                    }
                    let snapshot = &attachment.snapshot.value;
                    let attached = json!({
                        "type": "attached",
                        "target": {"machineId": "a", "daemonEpoch": "1", "sessionId": "s"},
                        "generation": (connection + 7).to_string(),
                        "cols": attached_cols,
                        "rows": attached_rows,
                        "startSequence": snapshot.history_start_sequence.unwrap_or(0).to_string(),
                        "endSequence": snapshot.history_end_sequence.unwrap_or(0).to_string(),
                        "replayGap": null,
                        "reattachResize": true
                    });
                    socket
                        .send(Message::Text(attached.to_string().into()))
                        .await
                        .unwrap();
                    let replay = encode_frame(
                        Metadata::Replay {
                            start: snapshot.history_start_sequence,
                            end: snapshot.history_end_sequence,
                            gap: None,
                        },
                        &snapshot.history,
                        false,
                    )
                    .unwrap();
                    socket.send(Message::Binary(replay.into())).await.unwrap();
                    if connection == 1 {
                        while let Some(Ok(msg)) = socket.recv().await {
                            if let Message::Text(text) = msg {
                                if text.contains("\"type\":\"resize\"") {
                                    break;
                                }
                            }
                        }
                        owner_hub.record_resize("s", 150, 40);
                        let live = owner_hub
                            .publish("s", redraw.as_bytes().to_vec())
                            .unwrap();
                        let frame = encode_frame(
                            Metadata::Output {
                                sequence: live.sequence,
                                gap: None,
                            },
                            redraw.as_bytes(),
                            false,
                        )
                        .unwrap();
                        socket.send(Message::Binary(frame.into())).await.unwrap();
                    }
                    while let Some(Ok(_)) = socket.recv().await {}
                })
            }
        }));

        let root = tempfile::tempdir().unwrap();
        let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
        let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
        let host = relay.pair(&service).await;
        let descriptor = Descriptor {
            host_id: host.host_id,
            generation: host.generation,
            target: m::RemoteTerminalTarget {
                machine_id: "a".into(),
                daemon_epoch: Epoch(1),
                session_id: "s".into(),
            },
            after_sequence: None,
        };
        let b_hub = Arc::new(TerminalOutputHub::new(64 * 1024));
        let mut proxy = Proxy::new(descriptor, b_hub.clone()).unwrap();
        proxy.remember_geometry(150, 40);
        proxy
            .reattach(&MachineClient::new(), &service)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), proxy.receive())
            .await
            .unwrap()
            .unwrap();

        // Phone takes over at 45 cols and prints output followed by the wrapped long prompt.
        owner_hub.record_resize("s", 45, 20);
        owner_hub.publish(
            "s",
            format!("printf 'shown-1\\n\\n\\n\\n'\r\nshown-1\r\n\r\n\r\n\r\n{PROMPT}"),
        );

        // Paired desktop B takes back at 150x40: receives Replay, then live post-SIGWINCH redraw.
        proxy
            .reattach(&MachineClient::new(), &service)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), proxy.receive())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), proxy.receive())
            .await
            .unwrap()
            .unwrap();

        let owner_screen = owner_hub.visible_screen_text("s").unwrap().text;
        let paired_screen = b_hub.visible_screen_text(proxy.id()).unwrap().text;
        assert_eq!(paired_screen, owner_screen);
        assert_eq!(
            paired_screen.lines().rev().find(|l| !l.trim().is_empty()),
            Some(PROMPT.trim_end())
        );
        assert_eq!(b_hub.current_geometry(proxy.id()), Some((150, 40)));
        let later = b_hub.subscribe_with_sequence(proxy.id(), None).unwrap();
        assert_eq!(shown_at(150, 40, &later.snapshot.history), owner_screen);

        drop(proxy);
        relay.shutdown().await;
        drop(service);
        root.close().unwrap();
    }
}

/// When an attach receives no Replay frame before live post-SIGWINCH output, the proxy moves its
/// local hub to `desired_geometry` before publishing that live frame so a wrapped prompt reflows
/// before readline's redraw lands.
#[tokio::test]
async fn live_redraw_after_empty_replay_resizes_proxy_hub_before_publish() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    const PROMPT: &str = "root@host:~/project/.ferryx-worktrees/project/fifth# ";
    let narrow_output = format!("shown-1\r\n\r\n\r\n{PROMPT}");
    let redraw = format!("\r\x1b[K\r{PROMPT}");

    let mut owner_screen = crate::terminal::screen_mirror::ScreenMirror::new(45, 20).unwrap();
    owner_screen.feed(narrow_output.as_bytes());
    owner_screen.resize(150, 40);
    owner_screen.feed(redraw.as_bytes());
    let expected = owner_screen.visible_rows().unwrap().into_screen().text;

    let attaches = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&attaches);
    let narrow_for_ws = narrow_output.clone();
    let redraw_for_ws = redraw.clone();
    let gateway = terminal_gateway(get(move |ws: WebSocketUpgrade| {
        let connection = served.fetch_add(1, SeqCst);
        let narrow_output = narrow_for_ws.clone();
        let redraw = redraw_for_ws.clone();
        async move {
            ws.on_upgrade(move |mut socket| async move {
                let attached = json!({
                    "type": "attached",
                    "target": {"machineId": "a", "daemonEpoch": "1", "sessionId": "s"},
                    "generation": (connection + 7).to_string(),
                    "cols": 45,
                    "rows": 20,
                    "startSequence": "1",
                    "endSequence": "1",
                    "replayGap": null,
                    "reattachResize": true
                });
                socket
                    .send(Message::Text(attached.to_string().into()))
                    .await
                    .unwrap();
                if connection == 0 {
                    let replay = encode_frame(
                        Metadata::Replay {
                            start: Some(1),
                            end: Some(1),
                            gap: None,
                        },
                        narrow_output.as_bytes(),
                        false,
                    )
                    .unwrap();
                    socket.send(Message::Binary(replay.into())).await.unwrap();
                } else {
                    while let Some(Ok(msg)) = socket.recv().await {
                        if let Message::Text(text) = msg {
                            if text.contains("\"type\":\"resize\"") {
                                break;
                            }
                        }
                    }
                    // No Metadata::Replay frame (empty delta); live post-resize redraw arrives first.
                    let live = encode_frame(
                        Metadata::Output {
                            sequence: 2,
                            gap: None,
                        },
                        redraw.as_bytes(),
                        false,
                    )
                    .unwrap();
                    socket.send(Message::Binary(live.into())).await.unwrap();
                }
                while let Some(Ok(_)) = socket.recv().await {}
            })
        }
    }));

    let root = tempfile::tempdir().unwrap();
    let relay = super::test_e2e_relay::MockE2eRelay::spawn("a", gateway).await;
    let service = super::service::PairedHostService::open_test_loopback(root.path().join("data"));
    let host = relay.pair(&service).await;
    let descriptor = Descriptor {
        host_id: host.host_id,
        generation: host.generation,
        target: m::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let b_hub = Arc::new(TerminalOutputHub::new(64 * 1024));
    let mut proxy = Proxy::new(descriptor, b_hub.clone()).unwrap();
    proxy.remember_geometry(45, 20);
    proxy
        .reattach(&MachineClient::new(), &service)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), proxy.receive())
        .await
        .unwrap()
        .unwrap();

    proxy.remember_geometry(150, 40);
    proxy
        .reattach(&MachineClient::new(), &service)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), proxy.receive())
        .await
        .unwrap()
        .unwrap();

    let paired_screen = b_hub.visible_screen_text(proxy.id()).unwrap().text;
    assert_eq!(paired_screen, expected);
    assert_eq!(
        paired_screen.lines().rev().find(|l| !l.trim().is_empty()),
        Some(PROMPT.trim_end())
    );
    assert_eq!(b_hub.current_geometry(proxy.id()), Some((150, 40)));

    drop(proxy);
    relay.shutdown().await;
    drop(service);
    root.close().unwrap();
}
