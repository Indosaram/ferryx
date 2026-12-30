//! Thin `src-tauri` re-export of [`ferryx_daemon::daemon::client`] plus the two
//! `src-tauri`-coupled inline tests (`native-terminal`/`tauri` and `ipc::supervisor`).

pub use ferryx_daemon::daemon::client::*;

#[cfg(all(test, unix, feature = "native-terminal"))]
mod native_input_tests {
    use super::*;
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    #[tokio::test]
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
            .attach_daemon_attachment::<tauri::AppHandle<tauri::test::MockRuntime>>(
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
}

/// A setup run stays open for its whole import turn; the desktop's other requests must not wait
/// for it.
#[cfg(all(test, unix, feature = "desktop"))]
mod turn_connection_tests {
    use super::*;
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::{mpsc, Notify};

    const BOUND: Duration = Duration::from_secs(10);

    /// A daemon that answers everything at once except a setup run, which it holds until released.
    /// A request naming a bot is refused first as hosted elsewhere when `elsewhere` is set.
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
                    let send = line.contains("\"supervisorSetup\"");
                    let answer = match kind {
                        "handshake" => serde_json::to_value(DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: std::process::id(),
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: vec![
                                ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY
                                    .into(),
                            ],
                            admission_time_unix_ms: None,
                        }),
                        "getCapabilities" => serde_json::to_value(DaemonResponse::CapabilitiesOk {
                            capabilities: vec![
                                ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY
                                    .into(),
                            ],
                        }),
                        _ if elsewhere && !forwarded && line.contains("\"work\"") => {
                            serde_json::to_value(DaemonResponse::Error {
                                message: "hosted elsewhere".into(),
                                code: Some(ferryx_hub_proto::holder::SUPERVISOR_NOT_HOSTED.into()),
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
        use ferryx_hub_proto::supervisor_chat::ChatOp;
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
        // A setup run answers only after its import turn.
        let send: DaemonRequest = serde_json::from_value(serde_json::json!({
            "type": "supervisorSetup",
            "request": {"action": "run", "importMemory": false, "projects": []},
            "supervisorId": "work",
        }))
        .unwrap();
        let sending = tokio::spawn({
            let client = client.clone();
            async move { crate::ipc::supervisor::send(&client, send).await }
        });
        tokio::time::timeout(BOUND, send_held.recv())
            .await
            .expect("the send reaches the daemon")
            .unwrap();

        for request in [
            chat(ChatOp::SupervisorSessions {}),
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
    async fn a_chat_read_and_a_snapshot_are_answered_while_a_setup_run_is_open() {
        others_are_answered_during_a_send(false).await;
    }

    #[tokio::test]
    async fn a_chat_read_and_a_snapshot_are_answered_while_a_forwarded_setup_run_is_open() {
        others_are_answered_during_a_send(true).await;
    }
}
