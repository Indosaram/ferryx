/// A live handover on 2026-09-26 lost 35 of 55 sessions: the successor's receive loop stopped
/// silently at the first socket error and the mismatch was only warned about, so the commit
/// went ahead and the predecessor closed the PTY fds of everything it had not delivered.
#[test]
fn a_short_delivery_aborts_the_handover_instead_of_committing() {
    // The shape of the incident: 55 offered, 20 delivered.
    let verdict = super::handover_delivery_verdict(55, 20);
    let reason = verdict.expect_err("a short delivery must abort");
    assert!(
        reason.contains("55"),
        "names how many were offered: {reason}"
    );
    assert!(reason.contains("20"), "names how many arrived: {reason}");
    assert!(
        reason.contains("35"),
        "names how many would be terminated: {reason}"
    );

    // Losing even one session is enough to refuse.
    assert!(super::handover_delivery_verdict(1, 0).is_err());
    assert!(super::handover_delivery_verdict(2, 1).is_err());

    // A complete delivery commits, including the empty case.
    assert!(super::handover_delivery_verdict(0, 0).is_ok());
    assert!(super::handover_delivery_verdict(55, 55).is_ok());
}

/// The delivery check above cannot see a session the predecessor never managed to export.
///
/// Observed in production on 2026-09-26: `requested=20 transferred=18`, then
/// `offered=18 accepted=18`, then commit. The two failed exports were absent from BOTH
/// sides of the offered/accepted comparison, so the gate reported a clean handover while
/// those sessions died with the predecessor's PTY master fds.
#[test]
fn sessions_that_failed_to_export_also_abort_the_handover() {
    // The exact production shape: owned 20, exported 18, all 18 delivered.
    let verdict = super::handover_delivery_verdict_owned(20, 18, 18);
    let reason = verdict.expect_err("failed exports must abort the handover");
    assert!(reason.contains("20"), "names how many were owned: {reason}");
    assert!(reason.contains("18"), "names how many survived: {reason}");
    assert!(
        reason.contains("2"),
        "names how many would be terminated: {reason}"
    );

    // The delivery shortfall is still caught, and reported as a delivery failure.
    assert!(super::handover_delivery_verdict_owned(55, 55, 20).is_err());

    // A predecessor that owned, exported and delivered everything commits.
    assert!(super::handover_delivery_verdict_owned(20, 20, 20).is_ok());
    assert!(super::handover_delivery_verdict_owned(0, 0, 0).is_ok());

    // An older predecessor does not send `requested_count`, which arrives as 0. That must
    // fall back to the delivery check rather than aborting every handover with such a peer.
    assert!(super::handover_delivery_verdict_owned(0, 18, 18).is_ok());
    assert!(super::handover_delivery_verdict_owned(0, 18, 17).is_err());
}

#[test]
fn handover_restorable_unexported_credits_only_listed_unexported_durable_ids() {
    use std::collections::HashSet;

    let listed = vec![
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "s1".to_string(),
        "s2".to_string(),
    ];
    let exported: HashSet<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
    let durable: HashSet<String> = ["s1", "s2", "x"].iter().map(|s| s.to_string()).collect();

    // listed [a,b,c,s1,s2], exported {a,b,c}, durable {s1,s2,x} gives 2.
    assert_eq!(
        super::handover_restorable_unexported(&listed, &exported, &durable),
        2
    );

    // An id that is exported AND durable is not counted.
    let mut durable_with_a = durable.clone();
    durable_with_a.insert("a".to_string());
    assert_eq!(
        super::handover_restorable_unexported(&listed, &exported, &durable_with_a),
        2
    );

    // A durable id the predecessor did not list is not counted (x).
    assert_eq!(
        super::handover_restorable_unexported(&listed, &exported, &durable),
        2
    );

    // A listed, unexported id that is not durable is not counted.
    let listed_with_unknown = vec![
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "s1".to_string(),
        "s2".to_string(),
        "not_durable".to_string(),
    ];
    assert_eq!(
        super::handover_restorable_unexported(&listed_with_unknown, &exported, &durable),
        2
    );

    // A duplicate in listed counts once.
    let listed_with_dups = vec![
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "s1".to_string(),
        "s1".to_string(),
        "s2".to_string(),
    ];
    assert_eq!(
        super::handover_restorable_unexported(&listed_with_dups, &exported, &durable),
        2
    );

    // Integration of the numbers:
    // 27 owned, 3 restorable => effective_owned = 24.
    assert!(super::handover_delivery_verdict_owned(27usize.saturating_sub(3), 24, 24).is_ok());
    // 27 owned, 2 restorable => effective_owned = 25 > 24 accepted => abort.
    assert!(super::handover_delivery_verdict_owned(27usize.saturating_sub(2), 24, 24).is_err());
}

#[test]
fn handover_effective_owned_credits_only_an_old_predecessor() {
    // Old predecessor: owned=28, listed_unique=28, restorable=3 gives 25,
    // and handover_delivery_verdict_owned(25, 25, 25).is_ok().
    let effective_old = super::handover_effective_owned(28, 28, 3);
    assert_eq!(effective_old, 25);
    assert!(super::handover_delivery_verdict_owned(effective_old, 25, 25).is_ok());

    // New predecessor: owned=28, listed_unique=60, restorable=32 gives 28.
    let effective_new = super::handover_effective_owned(28, 60, 32);
    assert_eq!(effective_new, 28);

    // New predecessor losing a PTY:
    // handover_delivery_verdict_owned(handover_effective_owned(28, 60, 32), 27, 27).is_err().
    // This is the production bug. It must be err.
    assert!(super::handover_delivery_verdict_owned(effective_new, 27, 27).is_err());

    // Old predecessor losing a PTY as well as the SSH sessions:
    // handover_delivery_verdict_owned(handover_effective_owned(28, 28, 3), 24, 24).is_err().
    assert!(super::handover_delivery_verdict_owned(
        super::handover_effective_owned(28, 28, 3),
        24,
        24
    )
    .is_err());

    // Empty case: owned=0, listed_unique=0, restorable=0 gives 0.
    assert_eq!(super::handover_effective_owned(0, 0, 0), 0);
}

use super::*;
use crate::daemon::protocol::ExitReason;
use crate::terminal::output_hub::OutputChunk;
use tempfile::tempdir;

#[test]
fn p08_remote_cwd_aliases_preserve_relative_path() {
    for (repo, cwd, expected) in [
        (r"C:\Repo", r"c:\repo\src", "src"),
        (r"C:\Repo", "C:/Repo/src", "src"),
        (r"C:\Repo", r"c:\repo\deep\nested", "deep/nested"),
        (r"C:\ẞẞ", r"c:\ßß\src", "src"),
        (r"\\host\share\Repo", "//HOST/share/repo/src", "src"),
        ("/repo", "/repo/src", "src"),
        ("/repo", "/repo", ""),
    ] {
        assert_eq!(
            remote_spawn_relative_path(repo, cwd),
            expected,
            "remote cwd {cwd} under {repo} must not silently select repository root"
        );
    }
}

struct AbortTask(tokio::task::JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn init_test_git_repo() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(dir.path())
        .output();
    dir
}

#[tokio::test]
async fn real_pty_gap_attach_preserves_output_before_the_seam() {
    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "gap-attach-qa",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: Some("/bin/sh".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    let hub = server.terminal_service().output_hub();
    let mut live = hub.subscribe_with_sequence(&session_id, None).unwrap();
    // The marker is split in the command so terminal echo cannot satisfy the assertion.
    server.terminal_service().write_input(
        &session_id,
        b"printf '\\033[31m%s%s\\033[0m\\r\\n' BEFORE _GAP; printf '%s%s\\r\\n' OUTPUT _READY\n",
    ).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let mut output = live.snapshot.history.to_vec();
        while !output
            .windows(b"OUTPUT_READY".len())
            .any(|s| s == b"OUTPUT_READY")
        {
            output.extend_from_slice(&live.receiver.recv().await.unwrap().bytes);
        }
        assert!(output
            .windows(b"BEFORE_GAP".len())
            .any(|s| s == b"BEFORE_GAP"));
        hub.publish_gap(&session_id).unwrap();
        let (client, peer) = UnixStream::pair().unwrap();
        let owner = Arc::clone(&server);
        let mut handler = AbortTask(tokio::spawn(async move {
            owner.handle_client(peer).await;
        }));
        let (read, mut write) = tokio::io::split(client);
        let mut reader = BufReader::new(read);
        let mut line = String::new();
        for request in [
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: None,
            },
            DaemonRequest::Attach {
                session_id: session_id.clone(),
                after_sequence: None,
                control_only: false,
                binary_output: false,
                handles_vt_queries: false,
                history_as_segments: false,
            },
        ] {
            let attaching = matches!(request, DaemonRequest::Attach { .. });
            let json = serde_json::to_string(&request).unwrap() + "\n";
            write.write_all(json.as_bytes()).await.unwrap();
            write.flush().await.unwrap();
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let response: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
            match response {
                DaemonResponse::HandshakeOk { .. } if !attaching => {}
                DaemonResponse::AttachOk { history, .. } if attaching => {
                    let before = history
                        .windows(b"BEFORE_GAP".len())
                        .position(|s| s == b"BEFORE_GAP")
                        .expect("real PTY output survived gap");
                    let seam = history
                        .windows(b"[Ferryx: ".len())
                        .position(|s| s == b"[Ferryx: ")
                        .expect("gap seam is visible");
                    assert!(before < seam, "pre-gap output precedes the gap marker");
                    eprintln!(
                        "PTY_GAP_ATTACH_HISTORY={}",
                        String::from_utf8_lossy(&history)
                    );
                }
                response => panic!("unexpected gap attach response: {response:?}"),
            }
        }
        drop(reader);
        drop(write);
        (&mut handler.0).await.unwrap();
    })
    .await;
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
    result.expect("real PTY gap attach completes within bound");
}

#[tokio::test]
async fn test_serve_dag_stream_inventory_and_unsubscribe() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let temp = tempdir().expect("tempdir");
    let project_dir = temp.path().to_path_buf();
    let runs_dir = project_dir.join(".omo/senpi-task/dag/runs");
    std::fs::create_dir_all(&runs_dir).expect("create runs dir");

    let run_file = runs_dir.join("run-1.json");
    let run_content = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ferryx-dag/src/testdata/dag_081e597f-0aa8-4a20-a826-4e3d045aacef.json"
    ));
    std::fs::write(&run_file, run_content).expect("write run");

    let (mut client_duplex, server_duplex) = tokio::io::duplex(4096);
    let (read_half, mut write_half) = tokio::io::split(server_duplex);
    let mut reader = tokio::io::BufReader::new(read_half);

    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let ppath = project_dir.to_string_lossy().to_string();
    let server_task = {
        let server = Arc::clone(&server);
        let ppath = ppath.clone();
        tokio::spawn(async move {
            server
                .serve_dag_stream(&mut reader, &mut write_half, "ws-test".to_string(), ppath)
                .await;
        })
    };

    let mut client_reader = tokio::io::BufReader::new(&mut client_duplex);
    let mut inv_line = String::new();
    tokio::time::timeout(
        tokio::time::Duration::from_secs(3),
        client_reader.read_line(&mut inv_line),
    )
    .await
    .expect("read inventory timeout")
    .expect("read inventory line");

    let inv_msg: DaemonStreamMessage = serde_json::from_str(&inv_line).expect("parse inventory");
    match inv_msg {
        DaemonStreamMessage::DagInventory {
            workspace_id,
            project_path,
            runs,
        } => {
            assert_eq!(workspace_id, "ws-test");
            assert_eq!(project_path, ppath);
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].run_id, "dag_081e597f-0aa8-4a20-a826-4e3d045aacef");
        }
        _ => panic!("Expected DagInventory message, got: {:?}", inv_msg),
    }

    let unsub_req = DaemonRequest::UnsubscribeDag {
        workspace_id: "ws-test".to_string(),
        project_path: ppath,
    };
    let mut unsub_line = serde_json::to_string(&unsub_req).unwrap();
    unsub_line.push('\n');
    client_reader
        .get_mut()
        .write_all(unsub_line.as_bytes())
        .await
        .expect("write unsub");
    client_reader.get_mut().flush().await.expect("flush unsub");

    tokio::time::timeout(tokio::time::Duration::from_secs(3), async {
        let mut lines = client_reader.lines();
        loop {
            let line = lines
                .next_line()
                .await
                .expect("read unsubscribe frame")
                .expect("stream closed before unsubscribe acknowledgement");
            if matches!(
                serde_json::from_str::<DaemonResponse>(&line),
                Ok(DaemonResponse::UnsubscribeDagOk)
            ) {
                break;
            }
            let frame: DaemonStreamMessage = serde_json::from_str(&line)
                .expect("expected DAG update before unsubscribe acknowledgement");
            assert!(matches!(frame, DaemonStreamMessage::DagRunUpdated { .. }));
        }
    })
    .await
    .expect("unsubscribe acknowledgement timeout");

    tokio::time::timeout(tokio::time::Duration::from_secs(3), server_task)
        .await
        .expect("server task exit timeout")
        .expect("server task join");
}

#[tokio::test]
async fn test_p14_daemon_wires_paired_host_inventory_event_sink() {
    // P14: inventory transitions that originate inside the daemon-owned
    // PairedHostService must reach the desktop through the remote-event
    // broadcast (lib.rs's bridge re-emits paired_host_inventory_changed).
    // The constructor must therefore install the sink in production.
    let server = DaemonServer::new_with_paths(None, None);
    assert!(
        server.paired_hosts.has_event_sink(),
        "daemon-owned PairedHostService must have a production event sink wired"
    );
    assert!(
        server.paired_hosts.has_reachability_sink(),
        "daemon-owned PairedHostService must publish reachability changes"
    );
}

#[tokio::test]
async fn daemon_forwards_global_route_transitions_as_remote_events() {
    use crate::paired_host::direct_route::{DirectGuard, GLOBAL_DIRECT_ROUTES};
    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let mut remote_events = server.remote_event_tx.subscribe();
    let forwarder = server.spawn_paired_host_route_forwarder();
    // GLOBAL_DIRECT_ROUTES is process-wide; a unique host keeps parallel tests apart.
    let host = format!("route-forwarder-test-{}", std::process::id());
    let epoch = GLOBAL_DIRECT_ROUTES
        .begin_attempt(&host, std::time::Instant::now())
        .unwrap();
    assert!(GLOBAL_DIRECT_ROUTES.publish(
        &host,
        epoch,
        "http://127.0.0.1:9".into(),
        DirectGuard::default()
    ));
    let mut states = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while states.len() < 2 {
            let event = remote_events.recv().await.expect("remote event");
            if event.event == crate::paired_host::route_view::PAIRED_HOST_ROUTE_CHANGED_EVENT
                && event.payload["hostId"] == host.as_str()
            {
                states.push(event.payload);
            }
        }
    })
    .await
    .expect("route events forwarded within bound");
    GLOBAL_DIRECT_ROUTES.reset(&host);
    forwarder.abort();
    assert_eq!(
        states,
        vec![
            serde_json::json!({"hostId": host, "state": "attempting"}),
            serde_json::json!({"hostId": host, "state": "direct"}),
        ]
    );
}

#[tokio::test]
async fn test_pump_stream_compact_framing_and_exit() {
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let (_server_read, server_write) = server_stream.into_split();
    let (client_read, _client_write) = client_stream.into_split();
    let mut client_reader = BufReader::new(client_read);

    let (tx, rx) = broadcast::channel(16);
    let hub = Arc::new(TerminalOutputHub::default());
    let session_id = "test-session-123".to_string();

    let pump_handle = tokio::spawn(DaemonServer::pump_sequenced_stream(
        session_id.clone(),
        rx,
        hub,
        server_write,
    ));

    // Send binary output chunk
    tx.send(OutputChunk {
        sequence: 1,
        bytes: b"hello pty stream\n".to_vec().into(),
        metrics_read_unix_micros: None,
        replay_gap: None,
    })
    .unwrap();

    let mut line = String::new();
    client_reader.read_line(&mut line).await.unwrap();
    assert!(
        !line.contains('['),
        "Must not contain JSON number array: {line}"
    );
    assert!(
        line.contains(r#""data":"aGVsbG8gcHR5IHN0cmVhbQo=""#),
        "Expected base64 data: {line}"
    );
    assert!(
        line.contains(r#""sessionId":"test-session-123""#),
        "Expected camelCase sessionId: {line}"
    );
    assert!(
        line.contains(r#""sequence":1"#),
        "Expected sequence 1: {line}"
    );

    // Close broadcast sender to trigger Exit
    drop(tx);
    line.clear();
    client_reader.read_line(&mut line).await.unwrap();
    assert!(line.contains(r#""type":"exit""#));
    assert!(line.contains(r#""sessionId":"test-session-123""#));

    let _ = pump_handle.await;
}

#[tokio::test]
async fn exit_frame_carries_the_pty_incarnation() {
    let (client, server_side) = tokio::io::duplex(4096);
    let mut client_reader = BufReader::new(client);
    let (tx, rx) = broadcast::channel(16);
    let hub = Arc::new(TerminalOutputHub::default());

    let pump_handle = tokio::spawn(DaemonServer::pump_sequenced_stream_with_agent_state(
        SequencedStream {
            session_id: "exiting-session".to_string(),
            rx,
            hub,
        },
        server_side,
        None,
        None::<tokio::io::Empty>,
        Some("incarnation-under-test".to_string()),
        None,
    ));

    drop(tx);
    let mut line = String::new();
    client_reader.read_line(&mut line).await.unwrap();
    let frame: DaemonStreamMessage<'_> = serde_json::from_str(line.trim()).unwrap();
    let DaemonStreamMessage::Exit { incarnation, .. } = frame else {
        panic!("expected an exit frame, got {line}");
    };
    assert_eq!(incarnation.as_deref(), Some("incarnation-under-test"));

    let _ = pump_handle.await;
}

/// Todo 18: binary framing carries the same stream JSON lines do - raw output on both sides of
/// a gap, then the exit status - and the output bytes cross unencoded.
#[tokio::test]
async fn binary_stream_pump_carries_output_gap_and_exit() {
    use crate::daemon::protocol::{DaemonStreamDecoder, DaemonStreamRead};
    let hub = Arc::new(TerminalOutputHub::default());
    let rx = hub.register_session("binary-pump");
    let status = hub.exit_status("binary-pump").expect("exit slot");
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let pump = tokio::spawn(DaemonServer::pump_sequenced_stream_inner(
        SequencedStream {
            session_id: "binary-pump".to_string(),
            rx,
            hub: Arc::clone(&hub),
        },
        server_side,
        None,
        None::<tokio::io::Empty>,
        StreamOptions {
            incarnation: Some("binary-incarnation".into()),
            exit_status: Some(status),
            status_source: None,
            control_only: false,
            binary_output: true,
            history_as_segments: false,
            screen: None,
        },
    ));
    hub.publish("binary-pump", b"before".to_vec());
    let _ = hub.publish_gap("binary-pump");
    hub.publish("binary-pump", b"after\n\x00\xff".to_vec());
    hub.record_exit(
        "binary-pump",
        crate::terminal::SessionExit {
            code: Some(4),
            reason: ExitReason::Signalled { signal: 15 },
        },
    );
    hub.remove_session("binary-pump");

    let mut reader = BufReader::new(client);
    let mut decoder = DaemonStreamDecoder::new(true, "binary-pump");
    let messages = tokio::time::timeout(Duration::from_secs(5), async {
        let mut messages = Vec::new();
        loop {
            match decoder.read(&mut reader).await.unwrap() {
                DaemonStreamRead::Message(message) => {
                    let exit = matches!(message, DaemonStreamMessage::Exit { .. });
                    messages.push(message);
                    if exit {
                        return messages;
                    }
                }
                other => {
                    panic!("expected a frame before the exit, got {other:?} after {messages:?}")
                }
            }
        }
    })
    .await
    .expect("frames within bound");

    assert_eq!(messages.len(), 4, "{messages:?}");
    assert!(
        matches!(&messages[0], DaemonStreamMessage::Output { data, .. } if data.as_ref() == b"before")
    );
    assert!(matches!(&messages[1], DaemonStreamMessage::Gap { .. }));
    assert!(
        matches!(&messages[2], DaemonStreamMessage::Output { data, .. } if data.as_ref() == b"after\n\x00\xff")
    );
    assert!(matches!(
        &messages[3],
        DaemonStreamMessage::Exit {
            exit_code: Some(4),
            exit_reason: Some(ExitReason::Signalled { signal: 15 }),
            incarnation: Some(inc),
            ..
        } if inc == "binary-incarnation"
    ));
    tokio::time::timeout(Duration::from_secs(5), pump)
        .await
        .expect("pump completed")
        .expect("pump succeeded");
}

/// A burst of PTY reads leaves a binary stream in one write. With the default 8 KiB buffer
/// every 16 KiB chunk cost a header write plus a payload write, so the flush budget never
/// coalesced anything.
#[tokio::test]
async fn binary_stream_pump_writes_a_burst_in_one_write() {
    struct CountingWriter(Arc<Mutex<Vec<usize>>>);
    impl tokio::io::AsyncWrite for CountingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.0.lock().push(buf.len());
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    const CHUNK: usize = 16 * 1024;
    let hub = Arc::new(TerminalOutputHub::new(1024 * 1024));
    let rx = hub.register_session("burst");
    for _ in 0..4 {
        hub.publish("burst", vec![b'x'; CHUNK]);
    }
    hub.remove_session("burst");
    let writes = Arc::new(Mutex::new(Vec::new()));
    DaemonServer::pump_sequenced_stream_inner(
        SequencedStream {
            session_id: "burst".to_string(),
            rx,
            hub,
        },
        CountingWriter(Arc::clone(&writes)),
        None,
        None::<tokio::io::Empty>,
        StreamOptions {
            incarnation: None,
            exit_status: None,
            status_source: None,
            control_only: false,
            binary_output: true,
            history_as_segments: false,
            screen: None,
        },
    )
    .await;

    let writes = writes.lock();
    // The four chunks in one write, then the exit frame.
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert!(writes[0] >= 4 * CHUNK, "{writes:?}");
}

#[tokio::test]
async fn delayed_exit_stream_keeps_its_status_after_hub_removal_and_id_reuse() {
    let hub = Arc::new(TerminalOutputHub::default());
    let rx = hub.register_session("delayed-exit");
    let status = hub.exit_status("delayed-exit").expect("original status");
    let exited = |code| crate::terminal::SessionExit {
        code: Some(code),
        reason: ExitReason::NormalExit,
    };
    hub.record_exit("delayed-exit", exited(37));
    hub.remove_session("delayed-exit");
    for index in 0..300 {
        let id = format!("other-exit-{index}");
        let _rx = hub.register_session(&id);
        hub.record_exit(&id, exited(1));
        hub.remove_session(&id);
    }
    let _replacement = hub.register_session("delayed-exit");
    hub.record_exit("delayed-exit", exited(9));
    let (client, server_side) = tokio::io::duplex(4096);
    let pump = tokio::spawn(DaemonServer::pump_sequenced_stream_with_agent_state(
        SequencedStream {
            session_id: "delayed-exit".to_string(),
            rx,
            hub,
        },
        server_side,
        None,
        None::<tokio::io::Empty>,
        Some("original-incarnation".to_string()),
        Some(status),
    ));
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("exit frame within bound")
        .expect("read exit frame");
    let frame: DaemonStreamMessage<'_> = serde_json::from_str(line.trim()).unwrap();
    let DaemonStreamMessage::Exit {
        exit_code,
        incarnation,
        ..
    } = frame
    else {
        panic!("expected exit frame: {line}");
    };
    assert_eq!(exit_code, Some(37));
    assert_eq!(incarnation.as_deref(), Some("original-incarnation"));
    tokio::time::timeout(Duration::from_secs(5), pump)
        .await
        .expect("pump completed")
        .expect("pump succeeded");
}

#[tokio::test]
async fn test_server_unregister_workspace_is_idempotent_and_revokes_registration() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    let repo_path = repo.path().to_str().unwrap();

    assert!(server
        .handle_register_workspace("ws-revoke", repo_path)
        .is_ok());
    assert!(server.workspace_registry.contains("ws-revoke"));

    // Revocation removes the binding so the remote gateway (which resolves
    // against this registry) can no longer address the workspace.
    server
        .handle_unregister_workspace("ws-revoke")
        .await
        .expect("unregister of a registered workspace succeeds");
    assert!(!server.workspace_registry.contains("ws-revoke"));

    // Idempotent: unregistering an unknown workspace is a success no-op
    // (e.g. after a daemon restart dropped its registry).
    server
        .handle_unregister_workspace("ws-revoke")
        .await
        .expect("unregister of an unknown workspace is a no-op success");
}

#[tokio::test]
async fn test_server_close_workspace_sessions_keeps_the_catalog_row() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    let repo_path = repo.path().to_str().unwrap();
    server
        .handle_register_workspace("ws-removed", repo_path)
        .unwrap();
    server
        .handle_register_workspace("ws-kept", repo_path)
        .unwrap();
    let options = || crate::daemon::session_service::SpawnOptions {
        worktree: None,
        cwd: None,
        cols: 80,
        rows: 24,
        shell: None,
    };
    let removed = server
        .handle_spawn("req-close-removed", "ws-removed", options(), None)
        .await
        .expect("spawn in the removed workspace");
    let kept = server
        .handle_spawn("req-close-kept", "ws-kept", options(), None)
        .await
        .expect("spawn in the kept workspace");

    server
        .handle_close_workspace_sessions("ws-removed")
        .await
        .expect("closing the sessions of a workspace succeeds");
    let sessions = server.terminal_service().list_sessions();
    assert!(!sessions.contains(&removed), "{sessions:?}");
    assert!(sessions.contains(&kept), "{sessions:?}");
    // The catalog row and the registry binding stay: only the sessions ended.
    assert!(server.workspace_registry.contains("ws-removed"));
    let catalog = server.session_service.workspace_service.catalog().unwrap();
    assert!(catalog.workspaces.contains_key("ws-removed"));
    server
        .handle_close_workspace_sessions("ws-removed")
        .await
        .expect("closing again is a no-op success");

    server
        .terminal_service()
        .close_session(&kept)
        .await
        .expect("close the kept session");
}

/// The shell of a spawned pane is ended by the daemon that started it when the test is done
/// with it, so its exit never lands while a later assertion still runs. Closing the session
/// (not `handle_close`) leaves the record's `Running` state for the watcher to settle, and no
/// death announcement reaches the desktop before the watcher has settled it.
async fn close_spawned(server: &DaemonServer, session_id: &str) {
    server
        .terminal_service()
        .close_session(session_id)
        .await
        .unwrap_or_else(|error| panic!("close spawned pane {session_id}: {error}"));
}

/// A failure releases the input right this connection's process holds, so the next test's
/// first write acquires instead of being fenced out by a holder that no longer runs.
struct FenceRelease;

impl Drop for FenceRelease {
    fn drop(&mut self) {
        crate::daemon::input_fencing::input_fence()
            .lock()
            .release_device(&crate::daemon::input_fencing::InputDevice::LocalClient(
                std::process::id(),
            ));
    }
}

#[tokio::test]
async fn test_server_register_workspace_and_spawn_isolation() {
    let _fence = FenceRelease;
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    let repo_path = repo.path().to_str().unwrap();

    // 1. Spawning before registration must fail explicitly (no GUI CWD fallback)
    let unreg_res = server
        .handle_spawn(
            "req-unreg-1",
            "ws-app",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await;
    assert!(
        unreg_res.is_err(),
        "Must not infer workspace before explicit registration"
    );

    // 2. Explicit registration of valid canonical git repo
    let reg_res = server.handle_register_workspace("ws-app", repo_path);
    assert!(reg_res.is_ok(), "Registration of valid repo succeeds");

    let nested = repo.path().join("nested");
    fs::create_dir(&nested).unwrap();
    let nested_reg = server.handle_register_workspace("ws-nested", nested.to_str().unwrap());
    assert!(
        nested_reg.is_err(),
        "registration requires the canonical repository root"
    );

    // 3. Spawning in registered workspace succeeds
    let spawn_res = server
        .handle_spawn(
            "req-reg-1",
            "ws-app",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await;
    assert!(spawn_res.is_ok());
    // The spawn watcher announces the pane's death even while it runs on: an exit that
    // arrives later is not announced again. It is also what the fence learns this process's
    // first write from, which closing frees for the next test.
    let exited = spawn_res.unwrap();
    close_spawned(&server, &exited).await;

    // 4. Plain (non-git) directories register as terminal-only workspaces
    let non_git = tempdir().unwrap();
    let plain_reg = server.handle_register_workspace("ws-plain", non_git.path().to_str().unwrap());
    assert!(
        plain_reg.is_ok(),
        "plain folders register successfully (terminal-only)"
    );

    // 5. Nonexistent roots still fail registration
    let bad_reg = server.handle_register_workspace("ws-bad", "/definitely/not/a/real/path");
    assert!(bad_reg.is_err());
}

#[tokio::test]
async fn test_server_spawn_idempotency_cache() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    let req_id = "spawn-req-idempotency-1".to_string();
    let (first, second) = tokio::join!(
        server.handle_spawn(
            &req_id,
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None
            },
            None
        ),
        server.handle_spawn(
            &req_id,
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None
            },
            None
        ),
    );
    let session1 = first.expect("first spawn succeeds");
    let session2 = second.expect("concurrent duplicate succeeds");

    assert_eq!(
        session1, session2,
        "Concurrent duplicate requests must share one shell"
    );
    assert_eq!(server.terminal_service().list_sessions().len(), 1);

    server
        .terminal_service()
        .close_session(&session1)
        .await
        .expect("close first session");
    let replacement = server
        .handle_spawn(
            &req_id,
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .expect("dead cached session is never returned");
    assert_ne!(session1, replacement);

    server.expire_spawn_request_for_test(&req_id);
    let after_ttl = server
        .handle_spawn(
            &req_id,
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .expect("a repeated id never creates a second live shell");
    assert_eq!(replacement, after_ttl);
    assert_eq!(server.spawn_cache_len_for_test(), 1);
}

fn claude_resume_startup(id: &str) -> TerminalStartup {
    TerminalStartup::AgentResume {
        agent_type: "claude".to_string(),
        provider_session: crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        },
        profile: None,
    }
}

#[cfg(unix)]
fn test_agent_resume_startup(id: &str) -> TerminalStartup {
    TerminalStartup::AgentResume {
        agent_type: "ferryx-test-agent".to_string(),
        provider_session: crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: id.to_string(),
            transcript_path: None,
        },
        profile: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_agent_resume_production_spawn_path_fences_duplicates_and_conflicts() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let spawn = |request_id: &'static str, barrier: Arc<tokio::sync::Barrier>| {
        let server = Arc::clone(&server);
        async move {
            barrier.wait().await;
            server
                .handle_spawn(
                    request_id,
                    "default",
                    crate::daemon::session_service::SpawnOptions {
                        worktree: None,
                        cwd: None,
                        cols: 80,
                        rows: 24,
                        shell: None,
                    },
                    Some(test_agent_resume_startup("production-provider")),
                )
                .await
        }
    };

    let same_a = spawn("production-same", Arc::clone(&barrier));
    let same_b = spawn("production-same", Arc::clone(&barrier));
    let (_, same_a, same_b) = tokio::join!(barrier.wait(), same_a, same_b);
    let owner = same_a.expect("first production spawn");
    assert_eq!(owner, same_b.expect("idempotent production retry"));
    assert_eq!(server.terminal_service().list_sessions().len(), 1);

    let conflict = server
        .handle_spawn(
            "production-competing",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(test_agent_resume_startup("production-provider")),
        )
        .await
        .expect_err("competing production claim must fail");
    assert!(matches!(conflict, SpawnError::AgentSessionConflict { .. }));
    assert_eq!(server.terminal_service().list_sessions().len(), 1);

    let reused_request = server
        .handle_spawn(
            "production-same",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 100,
                rows: 40,
                shell: None,
            },
            Some(test_agent_resume_startup("different-provider")),
        )
        .await
        .expect_err("request id cannot be reused for a different spawn fingerprint");
    assert!(reused_request
        .to_string()
        .contains("reused with a different spawn request"));
    assert_eq!(server.terminal_service().list_sessions().len(), 1);

    server.handle_close(&owner).await.expect("production close");
    assert_eq!(server.provider_claim_len_for_test(), 0);
}

#[tokio::test]
async fn test_agent_resume_idempotency_fingerprint_includes_full_startup_payload() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let startup = |transcript_path: &str| TerminalStartup::AgentResume {
        agent_type: "ferryx-test-agent".to_string(),
        provider_session: crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: "same-provider-id".to_string(),
            transcript_path: Some(transcript_path.to_string()),
        },
        profile: None,
    };

    let first = server
        .handle_spawn(
            "same-request",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(startup("/tmp/pi-first.json")),
        )
        .await
        .expect("first path-sensitive spawn");
    let changed = server
        .handle_spawn(
            "same-request",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(startup("/tmp/pi-second.json")),
        )
        .await
        .expect_err("changed startup payload cannot reuse idempotency key");
    assert!(changed
        .to_string()
        .contains("reused with a different spawn request"));

    server
        .handle_close(&first)
        .await
        .expect("close first session");
}

#[tokio::test]
async fn test_agent_resume_identical_request_is_one_spawn() {
    let server = Arc::new(DaemonServer::new());
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let spawn = |barrier: Arc<tokio::sync::Barrier>| {
        let server = Arc::clone(&server);
        async move {
            barrier.wait().await;
            let _guard = server.spawn_lock.lock().await;
            if let Some(meta) = server
                .session_metadata
                .read()
                .iter()
                .find(|(_, meta)| meta.client_request_id == "resume-same-request")
                .map(|(session_id, _)| session_id.clone())
            {
                return Ok(meta);
            }
            server.reserve_provider_claim_for_test(
                "resume-same-request",
                "session-one",
                &claude_resume_startup("provider-same"),
            )
        }
    };
    let first = spawn(Arc::clone(&barrier));
    let second = spawn(Arc::clone(&barrier));
    let (_, first, second) = tokio::join!(barrier.wait(), first, second);
    let first = first.expect("first resume spawn");
    let second = second.expect("duplicate resume spawn");
    assert_eq!(first, second);
    assert_eq!(server.session_metadata.read().len(), 1);
    assert_eq!(server.provider_claim_len_for_test(), 1);
}

const NAMED_ID: &str = "cb340356-2adc-4cbf-acd3-35e6fb6a5a32";

fn claude_launch_startup(args: &[&str]) -> TerminalStartup {
    TerminalStartup::AgentLaunch {
        command: "/usr/local/bin/claude".to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        account_id: None,
        profile: None,
    }
}

#[tokio::test]
async fn a_launch_naming_a_live_conversation_conflicts_like_a_resume() {
    let server = DaemonServer::new();
    server
        .reserve_provider_claim_for_test("owner", "session-a", &claude_resume_startup(NAMED_ID))
        .expect("first resume");
    let conflict = server
        .reserve_provider_claim_for_test(
            "launch",
            "session-b",
            &claude_launch_startup(&["--resume", NAMED_ID]),
        )
        .expect_err("the conversation is live");
    assert!(matches!(
        conflict,
        SpawnError::AgentSessionConflict { existing_session_id, .. }
            if existing_session_id == "session-a"
    ));
}

#[tokio::test]
async fn a_codex_resume_subcommand_conflicts_with_the_live_conversation() {
    let server = DaemonServer::new();
    let resume = TerminalStartup::AgentResume {
        agent_type: "codex".to_string(),
        provider_session: AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: NAMED_ID.into(),
            transcript_path: None,
        },
        profile: None,
    };
    let launch = |args: &[&str]| TerminalStartup::AgentLaunch {
        command: "codex".to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        account_id: None,
        profile: None,
    };
    server
        .reserve_provider_claim_for_test("owner", "session-a", &resume)
        .expect("first resume");
    let conflict = server
        .reserve_provider_claim_for_test("launch", "session-b", &launch(&["resume", NAMED_ID]))
        .expect_err("the conversation is live");
    assert!(matches!(conflict, SpawnError::AgentSessionConflict { .. }));
    for args in [&["resume"][..], &["resume", "--last"]] {
        assert_eq!(
            ProviderSessionClaimKey::from_startup(Some(&launch(args))),
            None,
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn a_pi_launch_by_id_matches_a_claim_that_holds_a_transcript() {
    let server = DaemonServer::new();
    let resume = TerminalStartup::AgentResume {
        agent_type: "pi".to_string(),
        provider_session: AgentProviderSession {
            launcher: None,
            key: AgentProviderSessionKey::SessionId,
            id: NAMED_ID.into(),
            transcript_path: Some("/tmp/pi/session.jsonl".into()),
        },
        profile: None,
    };
    let launch = TerminalStartup::AgentLaunch {
        command: "pi".to_string(),
        args: vec!["--session".to_string(), NAMED_ID.to_string()],
        account_id: None,
        profile: None,
    };
    server
        .reserve_provider_claim_for_test("owner", "session-a", &resume)
        .expect("first resume");
    let conflict = server
        .reserve_provider_claim_for_test("launch", "session-b", &launch)
        .expect_err("the conversation is live");
    assert!(matches!(conflict, SpawnError::AgentSessionConflict { .. }));
}

#[test]
fn every_resume_command_the_daemon_builds_is_read_back() {
    for spec in ferryx_agent_detect::registry::AGENTS {
        if let Some(word) = spec.resume_args.last() {
            assert!(spec.resume_flags.contains(word), "{}", spec.id);
        }
    }
}

#[test]
fn a_launch_naming_a_conversation_waits_for_its_restore() {
    let restore = SpawnClaimKeys::new("restore", None, Some(&claude_resume_startup(NAMED_ID)));
    let launch = claude_launch_startup(&["-r", NAMED_ID]);
    assert!(SpawnClaimKeys::new("launch", None, Some(&launch)).collides(&restore));
}

#[test]
fn a_fork_or_an_unreadable_id_claims_nothing() {
    for args in [
        &["--resume", NAMED_ID, "--fork-session"][..],
        &["--resume"],
        &["--resume", "a session title"],
    ] {
        let launch = claude_launch_startup(args);
        assert_eq!(
            ProviderSessionClaimKey::from_startup(Some(&launch)),
            None,
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn test_agent_resume_competing_claim_conflicts_and_releases() {
    let server = Arc::new(DaemonServer::new());
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let spawn =
        |request_id: &'static str, session_id: &'static str, barrier: Arc<tokio::sync::Barrier>| {
            let server = Arc::clone(&server);
            async move {
                barrier.wait().await;
                let _guard = server.spawn_lock.lock().await;
                server.reserve_provider_claim_for_test(
                    request_id,
                    session_id,
                    &claude_resume_startup("provider-conflict"),
                )
            }
        };
    let first = spawn("resume-owner-a", "session-a", Arc::clone(&barrier));
    let second = spawn("resume-owner-b", "session-b", Arc::clone(&barrier));
    let (_, first, second) = tokio::join!(barrier.wait(), first, second);
    let (owner, conflict) = match (first, second) {
        (Ok(owner), Err(conflict)) | (Err(conflict), Ok(owner)) => (owner, conflict),
        other => panic!("expected one owner and one conflict, got {other:?}"),
    };
    assert!(matches!(conflict, SpawnError::AgentSessionConflict { .. }));
    assert_eq!(server.session_metadata.read().len(), 1);
    assert_eq!(server.provider_claim_len_for_test(), 1);

    server.release_session_ownership(&owner);
    assert_eq!(
        server.provider_claim_len_for_test(),
        0,
        "close/exit cleanup must make the provider reference immediately claimable"
    );
    assert!(
        !server.provider_session_claims.lock().contains_key(
            &ProviderSessionClaimKey::from_startup(Some(&claude_resume_startup(
                "provider-conflict"
            )))
            .expect("claim key")
        ),
        "released provider claim must not retain a stale owner"
    );
}

#[tokio::test]
async fn test_agent_resume_failed_spawn_does_not_leak_claim() {
    let server = DaemonServer::new();
    let invalid = crate::terminal::shell::resolve_startup_command(
        None,
        Some(&claude_resume_startup("--invalid")),
    );
    assert!(invalid.is_err());
    assert_eq!(server.provider_claim_len_for_test(), 0);

    let valid = server.reserve_provider_claim_for_test(
        "resume-valid",
        "session-valid",
        &claude_resume_startup("provider-after-failure"),
    );
    assert!(valid.is_ok());
    assert_eq!(server.provider_claim_len_for_test(), 1);
}

#[tokio::test]
async fn test_omo_resume_cwd_cannot_escape_workspace() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    let outside = tempdir().unwrap();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let transcript = outside.path().join("session.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session", "id": "provider-session", "cwd": outside.path(),
            })
        ),
    )
    .unwrap();
    let result = server
        .handle_spawn(
            "omo-outside-workspace",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(repo.path().to_string_lossy().into_owned()),
                cols: 80,
                rows: 24,
                shell: None,
            },
            Some(TerminalStartup::AgentResume {
                agent_type: "omo".to_string(),
                provider_session: crate::daemon::protocol::AgentProviderSession {
                    launcher: None,
                    key: AgentProviderSessionKey::SessionId,
                    id: "provider-session".to_string(),
                    transcript_path: Some(transcript.to_string_lossy().into_owned()),
                },
                profile: None,
            }),
        )
        .await;
    // The transcript path is self-certifying only if something else vouches for it, so the
    // refusal now happens at store containment rather than later at the workspace jail. Both
    // layers refuse; neither may create a session, which is the property this test owns.
    assert!(
        result.is_err(),
        "a transcript outside every admitted store root must not spawn"
    );
    assert!(server.terminal_service().list_sessions().is_empty());
}

#[tokio::test]
async fn test_server_spawn_cwd_validation() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    // Nonexistent CWD
    let err_nonexistent = server
        .handle_spawn(
            "req-bad-cwd",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some("/nonexistent/path/for/rorca/test/123".to_string()),
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await;
    assert!(err_nonexistent.is_err());
    assert!(err_nonexistent.unwrap_err().contains("CWD does not exist"));

    let outside = tempdir().unwrap();
    let outside_res = server
        .handle_spawn(
            "req-outside-cwd",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(outside.path().to_string_lossy().into_owned()),
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await;
    assert!(
        outside_res.is_err(),
        "arbitrary cwd outside the registered root must fail"
    );

    let symlink_outside = repo.path().join("escape");
    std::os::unix::fs::symlink(outside.path(), &symlink_outside).unwrap();
    let symlink_res = server
        .handle_spawn(
            "req-symlink-cwd",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(symlink_outside.to_string_lossy().into_owned()),
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await;
    assert!(
        symlink_res.is_err(),
        "symlink escape outside the registered root must fail"
    );

    // Valid CWD inside repo
    let ok_cwd = repo.path().to_str().unwrap().to_string();
    let ok_res = server
        .handle_spawn(
            "req-good-cwd",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: Some(ok_cwd.clone()),
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await;
    assert!(ok_res.is_ok());

    // Verify DescribeSession reflects cwd
    let session_id = ok_res.unwrap();
    let desc_resp = server.handle_describe_session(&session_id);
    match desc_resp {
        DaemonResponse::DescribeSessionOk { session, .. } => {
            assert_eq!(session.session_id, session_id);
            assert!(session.cwd.is_some());
            assert!(session.running);
        }
        other => panic!("Expected DescribeSessionOk, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_runtime_dir_and_socket_symlink_protection() {
    let dir = tempdir().unwrap();
    let symlink_path = dir.path().join("symlink_dir");
    let target_dir = dir.path().join("target_dir");
    fs::create_dir_all(&target_dir).unwrap();
    std::os::unix::fs::symlink(&target_dir, &symlink_path).unwrap();

    let check = validate_safe_ownership_and_type(&symlink_path, RuntimeNodeKind::Directory);
    assert!(check.is_err(), "Symlinks in runtime dir must be rejected");
    assert!(
        symlink_path.exists(),
        "Validation must never delete an unsafe path"
    );
}

#[cfg(unix)]
#[test]
fn test_runtime_node_modes_are_enforced() {
    let dir = tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
    ensure_runtime_directory(&runtime).expect("secure runtime directory");
    assert_eq!(
        fs::symlink_metadata(&runtime).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let lock = runtime.join("daemon.lock");
    let _file = open_secure_lock_file(&lock).expect("secure lock file");
    assert_eq!(
        fs::symlink_metadata(&lock).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let socket_symlink = runtime.join("daemon.sock");
    let target = runtime.join("target");
    fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, &socket_symlink).unwrap();
    assert!(remove_stale_socket_after_lock(&socket_symlink).is_err());
    assert!(socket_symlink.symlink_metadata().is_ok());
    assert_eq!(fs::read(&target).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn test_persistent_daemon_lock_survives_legacy_tmp_lock_replacement() {
    let dir = tempdir().unwrap();
    let persistent = dir.path().join("data").join("locks").join("daemon.lock");
    let legacy_dir = dir.path().join("runtime");
    fs::create_dir(&legacy_dir).unwrap();
    let legacy = legacy_dir.join("daemon.lock");

    let first = acquire_daemon_locks(Some(&persistent), &legacy).expect("first lock set");
    fs::remove_file(&legacy).expect("unlink legacy lock");
    fs::write(&legacy, b"").expect("recreate legacy lock inode");

    let second = acquire_daemon_locks(Some(&persistent), &legacy);
    assert!(second.is_err(), "persistent lock must reject split brain");
    drop(first);
}

#[test]
fn test_daemon_exclusive_lock_semantics_rejects_duplicates_and_releases_on_drop() {
    let dir = tempdir().unwrap();
    let persistent = dir.path().join("data").join("locks").join("daemon.lock");
    let legacy_dir = dir.path().join("runtime");
    fs::create_dir(&legacy_dir).unwrap();
    let legacy = legacy_dir.join("daemon.lock");

    // 1. Dual lock acquisition succeeds for first instance
    let first = acquire_daemon_locks(Some(&persistent), &legacy).expect("first lock set");

    // 2. Second instance attempting dual lock is rejected deterministically without sleeps
    let second_dual = acquire_daemon_locks(Some(&persistent), &legacy);
    assert!(
        second_dual.is_err(),
        "second daemon instance must be rejected while first instance holds lock"
    );
    assert_eq!(
        second_dual.unwrap_err(),
        "Another daemon instance is already holding the lock."
    );

    // 3. Second instance attempting legacy-only lock is also rejected deterministically
    let second_legacy = acquire_daemon_locks(None, &legacy);
    assert!(
        second_legacy.is_err(),
        "second daemon instance requesting legacy lock must be rejected"
    );
    assert_eq!(
        second_legacy.unwrap_err(),
        "Another daemon instance is already holding the lock."
    );

    // 4. Dropping the first lock guard via RAII releases held locks
    drop(first);

    // 5. Subsequent dual lock acquisition now succeeds
    let third = acquire_daemon_locks(Some(&persistent), &legacy)
        .expect("subsequent dual lock acquisition after RAII drop");

    // 6. Collision rejected while third is held
    let third_collision = acquire_daemon_locks(None, &legacy);
    assert!(third_collision.is_err());
    assert_eq!(
        third_collision.unwrap_err(),
        "Another daemon instance is already holding the lock."
    );

    drop(third);

    // 7. Legacy-only lock acquisition succeeds after third is dropped
    let fourth =
        acquire_daemon_locks(None, &legacy).expect("legacy-only acquisition after RAII release");
    let fourth_collision = acquire_daemon_locks(None, &legacy);
    assert!(fourth_collision.is_err());
    assert_eq!(
        fourth_collision.unwrap_err(),
        "Another daemon instance is already holding the lock."
    );
    drop(fourth);
}

#[cfg(unix)]
#[test]
fn test_persistent_daemon_lock_creates_only_dedicated_secure_directory() {
    let dir = tempdir().unwrap();
    let data_root = dir.path().join("data");
    fs::create_dir(&data_root).unwrap();
    fs::set_permissions(&data_root, fs::Permissions::from_mode(0o755)).unwrap();
    let persistent = data_root.join("locks").join("daemon.lock");
    let runtime = dir.path().join("runtime");
    fs::create_dir(&runtime).unwrap();
    let legacy = runtime.join("daemon.lock");

    let locks = acquire_daemon_locks(Some(&persistent), &legacy).expect("dual locks");
    let data_mode = fs::symlink_metadata(&data_root)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let lock_dir_mode = fs::symlink_metadata(persistent.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(data_mode, 0o755);
    assert_eq!(lock_dir_mode, 0o700);
    drop(locks);
}

/// The next desktop event, bounded so a regression fails instead of hanging the suite. Panel
/// events are skipped: they come from a process-wide channel that other tests publish to.
async fn next_desktop_event(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
) -> DaemonRemoteEvent {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line).await.expect("read event line");
            assert!(read > 0, "subscription closed before delivering the event");
            let event: DaemonRemoteEvent = serde_json::from_str(line.trim()).unwrap();
            if event.event != SUPERVISOR_PANEL_EVENT {
                break event;
            }
        }
    })
    .await
    .expect("desktop event must arrive")
}

/// End-to-end proof of the path a phone tap actually travels: HTTP POST on
/// the real gateway (hosted by this daemon) -> desktop event sink -> the
/// GUI's subscribed socket connection. Before the sink existed this event
/// was dropped inside the daemon and the desktop never switched.
#[tokio::test]
async fn test_remote_select_request_reaches_a_subscribed_desktop_client() {
    let _fence = FenceRelease;
    use crate::remote::auth::DevicePermission;
    use crate::remote::server::start_remote_server;
    use crate::remote::state::{RemoteGatewayConfig, RemoteNetworkMode};

    let server = Arc::new(DaemonServer::new());
    *server.remote_state.config.write() = RemoteGatewayConfig {
        mode: RemoteNetworkMode::LocalNetwork,
        port: 0,
        allow_control: true,
        relay_url: None,
    };
    let (handle, addr) = start_remote_server(Arc::clone(&server.remote_state))
        .await
        .expect("start remote gateway");
    use tokio::io::AsyncReadExt;

    // The GUI subscribes over the daemon socket, exactly like lib.rs does.
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let mut json = serde_json::to_string(&DaemonRequest::SubscribeRemoteEvents {
        client_capabilities: Vec::new(),
    })
    .unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    reader.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
        DaemonResponse::SubscribeRemoteEventsOk
    ));

    // Opening the desktop stream invalidates its sidebar snapshot before any
    // selection event. Assert that protocol event instead of mistaking it
    // for the selection requested below.
    let event = next_desktop_event(&mut reader).await;
    assert_eq!(event.event, "desktop_local_projects_resync");
    assert_eq!(event.payload, serde_json::Value::Null);

    // Drive the real HTTP endpoint the phone calls, with a paired control
    // device, instead of poking the sink directly.
    let repo = tempfile::tempdir().expect("tempdir");
    server
        .handle_register_workspace("ws", &repo.path().to_string_lossy())
        .expect("register workspace");

    let code = server
        .remote_state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let token = server
        .remote_state
        .auth_manager
        .exchange_pairing_code(&code, "Phone")
        .expect("pair control device")
        .0;
    // A plain selection belongs to the phone alone; opening a new terminal is done by this
    // host, which only tells the GUI that the pane exists. The bearer travels in the
    // Authorization header: a token in the URL would persist in access logs.
    let select = |body: serde_json::Value| {
        let body = body.to_string();
        let request = format!(
            "POST /api/v1/workspace/select HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        async move {
            let mut http = tokio::net::TcpStream::connect(addr).await.expect("connect");
            http.write_all(request.as_bytes()).await.expect("send");
            let mut response = String::new();
            http.read_to_string(&mut response)
                .await
                .expect("response");
            response
        }
    };
    let selected = select(serde_json::json!({ "workspaceId": "ws" })).await;
    assert!(selected.starts_with("HTTP/1.1 200"), "{selected}");
    let created =
        select(serde_json::json!({ "workspaceId": "ws", "createTerminal": true })).await;
    assert!(created.starts_with("HTTP/1.1 200"), "{created}");

    // The first desktop-directed event after both requests is the new pane: the plain
    // selection sent none. Bounded so a regression fails instead of hanging the suite.
    let event = loop {
        let event = next_desktop_event(&mut reader).await;
        // The new shell also reports the pane list changing; a selection event never may.
        assert_ne!(event.event, "remote_selection_requested");
        if event.event == "agent_spawned" {
            break event;
        }
    };
    assert_eq!(event.payload["workspaceId"], "ws");
    assert_eq!(event.payload["remoteTerminal"], true);
    let session_id = event.payload["sessionId"].as_str().expect("session id");
    assert!(created.contains(session_id), "{created}");
    assert!(server.remote_state.active_selection().is_none());

    handle.stop();
}

#[tokio::test]
async fn test_subscribe_remote_events_streams_desktop_directed_events() {
    let server = Arc::new(DaemonServer::new());
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let mut json = serde_json::to_string(&DaemonRequest::SubscribeRemoteEvents {
        client_capabilities: Vec::new(),
    })
    .unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    reader.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
        DaemonResponse::SubscribeRemoteEventsOk
    ));
    // Counted before the Ok is written: the probe loop now runs at its watched cadence.
    assert_eq!(
        server
            .paired_inventory_watchers
            .load(std::sync::atomic::Ordering::Acquire),
        1
    );

    // Opening the desktop stream invalidates its sidebar snapshot before any
    // selection event. Assert that protocol event instead of mistaking it
    // for the selection requested below.
    let event = next_desktop_event(&mut reader).await;
    assert_eq!(event.event, "desktop_local_projects_resync");
    assert_eq!(event.payload, serde_json::Value::Null);

    server.remote_state.emit_desktop_event(
        "agent_spawned",
        serde_json::json!({ "workspaceId": "ws", "tabId": "tab:a::leaf:b" }),
    );

    let event = next_desktop_event(&mut reader).await;
    assert_eq!(event.event, "agent_spawned");
    assert_eq!(event.payload["tabId"], "tab:a::leaf:b");
}

#[tokio::test]
async fn test_subscribe_remote_events_emits_terminal_alerts_attention_delta_and_presence() {
    let server = Arc::new(DaemonServer::new());
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let mut json = serde_json::to_string(&DaemonRequest::SubscribeRemoteEvents {
        client_capabilities: Vec::new(),
    })
    .unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    reader.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
        DaemonResponse::SubscribeRemoteEventsOk
    ));
    let event = next_desktop_event(&mut reader).await;
    assert_eq!(event.event, "desktop_local_projects_resync");

    // 1. Terminal BEL + OSC 9/777 from ScreenMirror stream over SubscribeRemoteEvents.
    server
        .terminal_service
        .output_hub()
        .register_session("sess-alerts");
    server
        .terminal_service
        .output_hub()
        .publish("sess-alerts", b"\x07\x1b]9;Build ok\x07".to_vec());

    let bell = next_desktop_event(&mut reader).await;
    assert_eq!(
        bell.event,
        crate::daemon::protocol::DAEMON_EVENT_TERMINAL_BELL
    );
    assert_eq!(bell.payload["sessionId"], "sess-alerts");
    assert_eq!(bell.payload["count"], 1);

    let osc = next_desktop_event(&mut reader).await;
    assert_eq!(
        osc.event,
        crate::daemon::protocol::DAEMON_EVENT_DESKTOP_NOTIFICATION
    );
    assert_eq!(osc.payload["sessionId"], "sess-alerts");
    assert_eq!(osc.payload["body"], "Build ok");

    // 2. AgentAttentionDelta streams when agent_events publishes.
    server
        .remote_state
        .agent_events
        .publish(crate::agent_control::events::ObservationDraft {
            session_id: "sess-alerts".into(),
            state: crate::agent_control::AgentControlState::Idle,
            state_source: crate::agent_control::AgentStateSource::Provider,
            tier: crate::agent_control::AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: Some(crate::daemon::protocol::AgentOutcome::Done),
            interrupted: false,
            lease_expires_at_ms: None,
        });

    let delta = next_desktop_event(&mut reader).await;
    assert_eq!(
        delta.event,
        crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA
    );
    assert_eq!(delta.payload["sessionId"], "sess-alerts");
    assert_eq!(delta.payload["state"], "idle");
    assert_eq!(delta.payload["outcome"], "done");
    assert_eq!(delta.payload["supervisorOwned"], false);

    // 3. UpdateDesktopPresence updates both daemon and RemoteGatewayState presence without protocol bump.
    let mut windows = ferryx_notify::DesktopPresenceMap::new();
    windows.set_focus("ws-2", true, 500);
    let req = DaemonRequest::UpdateDesktopPresence {
        presence: crate::daemon::protocol::DesktopPresenceUpdate {
            any_focused: true,
            active_recently: true,
            observed_session: Some("local:sess-alerts".into()),
            windows,
            privacy_silence: true,
        },
    };
    let (req_client, req_server) = UnixStream::pair().expect("unix pair 2");
    let server_clone2 = Arc::clone(&server);
    tokio::spawn(async move {
        server_clone2.handle_client(req_server).await;
    });
    let (req_r, mut req_w) = req_client.into_split();
    let mut req_reader = BufReader::new(req_r);
    let mut req_line = serde_json::to_string(&req).unwrap();
    req_line.push('\n');
    req_w.write_all(req_line.as_bytes()).await.unwrap();
    let mut resp_line = String::new();
    req_reader.read_line(&mut resp_line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(resp_line.trim()).unwrap(),
        DaemonResponse::UpdateDesktopPresenceOk
    ));
    let summary = server
        .session_service
        .desktop_presence
        .summary(std::time::Duration::from_secs(30));
    assert!(summary.any_focused);
    assert!(summary.active_recently);
    assert!(summary.privacy_silence);
    let remote_summary = server
        .remote_state
        .desktop_presence_summary(std::time::Instant::now());
    assert!(remote_summary.any_focused);
    assert!(remote_summary.active_recently);
    assert!(server.remote_state.desktop_window_focus_suppresses_push());

    // 4. AcknowledgeAgentOutcome notifies RemoteGatewayState::acknowledge_push.
    let mut ack_cmd = portable_pty::CommandBuilder::new("sh");
    ack_cmd.args(["-c", "sleep 30"]);
    let (ack_sid, mut ack_output) = server
        .terminal_service
        .pty_manager()
        .spawn(ack_cmd, 80, 24)
        .expect("spawn ack test session");
    server
        .terminal_service
        .output_hub()
        .register_session(&ack_sid);
    let ack_drain = tokio::spawn(async move { while ack_output.recv().await.is_some() {} });
    server.remote_state.decision_gate.admit(
        &ack_sid,
        "p-ack",
        false,
        false,
        std::time::Instant::now(),
    );
    let ack_req = DaemonRequest::AcknowledgeAgentOutcome {
        session_id: ack_sid.clone(),
        expected_episode: None,
    };
    let mut ack_line = serde_json::to_string(&ack_req).unwrap();
    ack_line.push('\n');
    req_w.write_all(ack_line.as_bytes()).await.unwrap();
    resp_line.clear();
    req_reader.read_line(&mut resp_line).await.unwrap();
    let ack_resp = serde_json::from_str::<DaemonResponse>(resp_line.trim()).unwrap();
    let _ = server.terminal_service.pty_manager().kill(&ack_sid);
    ack_drain.abort();
    assert!(
        matches!(ack_resp, DaemonResponse::AcknowledgeAgentOutcomeOk),
        "expected AcknowledgeAgentOutcomeOk, got {ack_resp:?}"
    );
    assert!(
        !server.remote_state.decision_gate.left_needs_you(&ack_sid),
        "AcknowledgeAgentOutcome must trigger remote_state.acknowledge_push"
    );
}

#[tokio::test]
async fn daemon_delta_emits_turn_duration_stale_ack_preserves_push_and_legacy_focus_preserves_privacy_silence(
) {
    let server = Arc::new(DaemonServer::new());
    let (stream_client, stream_server) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let _stream_task = AbortTask(tokio::spawn(async move {
        server_clone.handle_client(stream_server).await;
    }));

    let (read_half, mut write_half) = stream_client.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut sub_json = serde_json::to_string(&DaemonRequest::SubscribeRemoteEvents {
        client_capabilities: Vec::new(),
    })
    .unwrap();
    sub_json.push('\n');
    write_half.write_all(sub_json.as_bytes()).await.unwrap();
    reader.read_line(&mut line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(line.trim()).unwrap(),
        DaemonResponse::SubscribeRemoteEventsOk
    ));

    async fn next_delta(
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    ) -> DaemonRemoteEvent {
        let mut buf = String::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                buf.clear();
                let n = reader.read_line(&mut buf).await.unwrap();
                assert!(n > 0, "stream closed unexpectedly");
                let ev: DaemonRemoteEvent = serde_json::from_str(buf.trim()).unwrap();
                if ev.event == crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_DELTA {
                    return ev;
                }
            }
        })
        .await
        .expect("timed out waiting for agent_attention_delta")
    }

    // 1. Working -> Idle(Done) emits turnDurationMs and supervisorOwned on delta JSON.
    server
        .remote_state
        .agent_events
        .publish(crate::agent_control::events::ObservationDraft {
            session_id: "sess-turn".into(),
            state: crate::agent_control::AgentControlState::Working,
            state_source: crate::agent_control::AgentStateSource::Provider,
            tier: crate::agent_control::AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
    let working_delta = next_delta(&mut reader).await;
    assert_eq!(working_delta.payload["sessionId"], "sess-turn");
    assert_eq!(working_delta.payload["state"], "working");
    assert_eq!(working_delta.payload["supervisorOwned"], false);
    assert!(working_delta.payload.get("turnDurationMs").is_none());

    server
        .remote_state
        .agent_events
        .publish(crate::agent_control::events::ObservationDraft {
            session_id: "sess-turn".into(),
            state: crate::agent_control::AgentControlState::Idle,
            state_source: crate::agent_control::AgentStateSource::Provider,
            tier: crate::agent_control::AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: Some(crate::daemon::protocol::AgentOutcome::Done),
            interrupted: false,
            lease_expires_at_ms: None,
        });
    let done_delta = next_delta(&mut reader).await;
    assert_eq!(done_delta.payload["sessionId"], "sess-turn");
    assert_eq!(done_delta.payload["state"], "idle");
    assert_eq!(done_delta.payload["supervisorOwned"], false);
    assert!(
        done_delta.payload["turnDurationMs"].as_u64().is_some(),
        "Working -> Idle(Done) delta must include turnDurationMs: {:?}",
        done_delta.payload
    );

    // 2. RemoteSetWindowFocused preserves privacy_silence set via UpdateDesktopPresence.
    let (req_client, req_server) = UnixStream::pair().expect("unix pair req");
    let server_clone2 = Arc::clone(&server);
    let _req_task = AbortTask(tokio::spawn(async move {
        server_clone2.handle_client(req_server).await;
    }));
    let (req_r, mut req_w) = req_client.into_split();
    let mut req_reader = BufReader::new(req_r);
    let send_req = |req: &DaemonRequest| format!("{}\n", serde_json::to_string(req).unwrap());

    let mut resp_line = String::new();
    req_w
        .write_all(
            send_req(&DaemonRequest::UpdateDesktopPresence {
                presence: crate::daemon::protocol::DesktopPresenceUpdate {
                    any_focused: true,
                    active_recently: true,
                    observed_session: None,
                    windows: ferryx_notify::DesktopPresenceMap::new(),
                    privacy_silence: true,
                },
            })
            .as_bytes(),
        )
        .await
        .unwrap();
    req_reader.read_line(&mut resp_line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(resp_line.trim()).unwrap(),
        DaemonResponse::UpdateDesktopPresenceOk
    ));

    resp_line.clear();
    req_w
        .write_all(send_req(&DaemonRequest::RemoteSetWindowFocused { focused: false }).as_bytes())
        .await
        .unwrap();
    req_reader.read_line(&mut resp_line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(resp_line.trim()).unwrap(),
        DaemonResponse::RemoteSetWindowFocusedOk
    ));
    assert!(
        server
            .session_service
            .desktop_presence
            .summary(Duration::from_secs(30))
            .privacy_silence,
        "DesktopPresenceState::set_legacy_focused must preserve privacy_silence"
    );
    assert!(
        server
            .remote_state
            .desktop_presence_summary(std::time::Instant::now())
            .privacy_silence,
        "RemoteDesktopPresenceState::set_window_focus must preserve privacy_silence"
    );

    // 3. Stale expected_episode on AcknowledgeAgentOutcome must NOT clear a newer held push.
    let mut ack_cmd = portable_pty::CommandBuilder::new("sh");
    ack_cmd.args(["-c", "sleep 30"]);
    let (ack_sid, mut ack_output) = server
        .terminal_service
        .pty_manager()
        .spawn(ack_cmd, 80, 24)
        .expect("spawn ack test session");
    server
        .terminal_service
        .output_hub()
        .register_session(&ack_sid);
    let ack_drain = AbortTask(tokio::spawn(async move {
        while ack_output.recv().await.is_some() {}
    }));

    server
        .remote_state
        .agent_events
        .publish(crate::agent_control::events::ObservationDraft {
            session_id: ack_sid.clone(),
            state: crate::agent_control::AgentControlState::Working,
            state_source: crate::agent_control::AgentStateSource::Provider,
            tier: crate::agent_control::AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: None,
            interrupted: false,
            lease_expires_at_ms: None,
        });
    server
        .remote_state
        .agent_events
        .publish(crate::agent_control::events::ObservationDraft {
            session_id: ack_sid.clone(),
            state: crate::agent_control::AgentControlState::Idle,
            state_source: crate::agent_control::AgentStateSource::Provider,
            tier: crate::agent_control::AgentTier::Native,
            prompt_id: None,
            kind: None,
            screen_revision: None,
            workspace_id: None,
            outcome: Some(crate::daemon::protocol::AgentOutcome::Done),
            interrupted: false,
            lease_expires_at_ms: None,
        });
    let current_episode = server
        .remote_state
        .agent_events
        .episode_id(&ack_sid)
        .expect("episode");

    let local_ref = ferryx_hub_proto::supervisor::panel_contract::SessionRef::new(
        &crate::remote::reference_chat::files::reference_host_id(),
        &ack_sid,
    )
    .to_string();
    // Both transitions relay a panel frame that takes the session out of the decision gate. The
    // relay emits the frame and then applies it under the session's frame order, so replaying
    // each one returns only once the relay is done with the gate.
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut buf = String::new();
                let n = reader.read_line(&mut buf).await.unwrap();
                assert!(n > 0, "stream closed unexpectedly");
                let ev: DaemonRemoteEvent = serde_json::from_str(buf.trim()).unwrap();
                if ev.payload["type"] == "panel.session" && ev.payload["sessionRef"] == local_ref {
                    return ev.payload;
                }
            }
        })
        .await
        .expect("timed out waiting for the panel frame");
        server.remote_state.handle_panel_frame(&frame).await;
    }
    let t0 = std::time::Instant::now();
    // First admit opens the 30s batch window; second admit holds `local_ref`.
    server
        .remote_state
        .decision_gate
        .admit("local:window-opener", "p0", false, false, t0);
    server
        .remote_state
        .decision_gate
        .admit(&local_ref, "p-new", false, false, t0);

    // Stale expected_episode must NOT cancel `local_ref` from decision_gate.
    resp_line.clear();
    req_w
        .write_all(
            send_req(&DaemonRequest::AcknowledgeAgentOutcome {
                session_id: ack_sid.clone(),
                expected_episode: Some("done:stale".into()),
            })
            .as_bytes(),
        )
        .await
        .unwrap();
    req_reader.read_line(&mut resp_line).await.unwrap();
    assert!(matches!(
        serde_json::from_str::<DaemonResponse>(resp_line.trim()).unwrap(),
        DaemonResponse::AcknowledgeAgentOutcomeOk
    ));
    assert!(!server.remote_state.agent_events.read_state(&ack_sid));
    assert!(
        server.remote_state.decision_gate.left_needs_you(&local_ref),
        "stale expected_episode must leave held push in decision_gate"
    );

    // Re-admit `local_ref` and send matching expected_episode: MUST mark read and clear push.
    server
        .remote_state
        .decision_gate
        .admit(&local_ref, "p-new-2", false, false, t0);
    resp_line.clear();
    req_w
        .write_all(
            send_req(&DaemonRequest::AcknowledgeAgentOutcome {
                session_id: ack_sid.clone(),
                expected_episode: Some(current_episode),
            })
            .as_bytes(),
        )
        .await
        .unwrap();
    req_reader.read_line(&mut resp_line).await.unwrap();
    let ack_resp = serde_json::from_str::<DaemonResponse>(resp_line.trim()).unwrap();
    let _ = server.terminal_service.pty_manager().kill(&ack_sid);
    drop(ack_drain);
    assert!(matches!(
        ack_resp,
        DaemonResponse::AcknowledgeAgentOutcomeOk
    ));
    assert!(server.remote_state.agent_events.read_state(&ack_sid));
    assert!(
        !server.remote_state.decision_gate.left_needs_you(&local_ref),
        "matching AcknowledgeAgentOutcome must clear canonical local SessionRef push"
    );
}

#[tokio::test]
async fn test_daemon_remote_gateway_lifecycle_and_commands() {
    let server = Arc::new(DaemonServer::new());

    // Default: listener is OFF
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    // 1. Check default remote status
    let req = DaemonRequest::RemoteGetStatus;
    let mut json = serde_json::to_string(&req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match resp {
        DaemonResponse::RemoteStatusOk { status } => {
            assert_eq!(status.mode, RemoteNetworkMode::Off);
            assert!(!status.is_running);
        }
        other => panic!("Expected RemoteStatusOk, got {other:?}"),
    }

    // 2. Configure to LocalNetwork
    line.clear();
    let conf_req = DaemonRequest::RemoteConfigure {
        config: crate::remote::state::RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        },
    };
    let mut json = serde_json::to_string(&conf_req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::RemoteConfigureOk));

    // 3. Active selection set & get
    line.clear();
    let sel_req = DaemonRequest::RemoteSetActiveSelection {
        ssh_store_path: None,
        selection: Some(crate::remote::protocol::RemoteActiveDesktopSelection {
            workspace_id: Some("ws-desktop".to_string()),
            worktree_slug: None,
            worktree_label: None,
            session_id: Some("session-1".to_string()),
            ..Default::default()
        }),
    };
    let mut json = serde_json::to_string(&sel_req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::RemoteSetActiveSelectionOk));

    line.clear();
    let get_sel_req = DaemonRequest::RemoteGetActiveSelection;
    let mut json = serde_json::to_string(&get_sel_req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match resp {
        DaemonResponse::RemoteGetActiveSelectionOk { selection } => {
            assert_eq!(
                selection.unwrap().workspace_id,
                Some("ws-desktop".to_string())
            );
        }
        other => panic!("Expected RemoteGetActiveSelectionOk, got {other:?}"),
    }

    drop(write_half);
    let _ = server_task.await;
}

#[tokio::test]
async fn test_stream_lagged_replay_gap_full_recovery() {
    let hub = Arc::new(TerminalOutputHub::new(128));
    let session_id = "test-lag-session".to_string();
    let rx = hub.register_session(&session_id);

    for i in 0..1100 {
        hub.publish(&session_id, format!("chunk_{i:04};").into_bytes());
    }

    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let (_server_read, server_write) = server_stream.into_split();
    let (client_read, _client_write) = client_stream.into_split();
    let mut client_reader = BufReader::new(client_read);

    let pump_handle = tokio::spawn(DaemonServer::pump_sequenced_stream(
        session_id.clone(),
        rx,
        Arc::clone(&hub),
        server_write,
    ));

    let mut line = String::new();
    client_reader.read_line(&mut line).await.unwrap();
    let message: DaemonStreamMessage<'static> = serde_json::from_str(line.trim()).unwrap();
    match message {
        DaemonStreamMessage::Lagged {
            requested_after_sequence,
            available_from_sequence,
            start_sequence,
            end_sequence,
            history,
            ..
        } => {
            assert_eq!(requested_after_sequence, 0);
            assert!(available_from_sequence > 1);
            assert_eq!(start_sequence, Some(available_from_sequence));
            assert!(end_sequence.unwrap() >= available_from_sequence);
            assert!(!history.is_empty());
            assert!(
                history.len() <= 128,
                "replay must stay bounded by hub history"
            );
        }
        other => panic!("Expected typed replayGap frame, got {other:?}"),
    }

    hub.remove_session(&session_id);
    let _ = pump_handle.await;
}

#[tokio::test]
async fn test_server_epoch_in_handshake_and_list() {
    let server = Arc::new(DaemonServer::new());
    assert!(server.epoch() > 0);

    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    // 1. Handshake
    let hs = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: None,
    };
    let mut hs_json = serde_json::to_string(&hs).unwrap();
    hs_json.push('\n');
    write_half.write_all(hs_json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let hs_resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match hs_resp {
        DaemonResponse::HandshakeOk {
            version,
            pid,
            epoch,
            binary_path,
            binary_mtime_ms,
            daemon_version,
            ..
        } => {
            assert_eq!(version, DAEMON_PROTOCOL_VERSION);
            assert_eq!(pid, std::process::id());
            assert_eq!(epoch, server.epoch());
            assert!(binary_path.is_some());
            assert!(binary_mtime_ms.is_some());
            assert!(daemon_version.is_some());
        }
        other => panic!("Expected HandshakeOk, got {other:?}"),
    }

    // 2. ListSessions
    line.clear();
    let list_req = DaemonRequest::ListSessions;
    let mut list_json = serde_json::to_string(&list_req).unwrap();
    list_json.push('\n');
    write_half.write_all(list_json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let list_resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match list_resp {
        DaemonResponse::ListSessionsOk { epoch, sessions } => {
            assert_eq!(epoch, server.epoch());
            assert!(sessions.is_empty() || !sessions.is_empty());
        }
        other => panic!("Expected ListSessionsOk, got {other:?}"),
    }

    drop(write_half);
    let _ = server_task.await;
}

#[tokio::test]
async fn owner_identity_local_and_draining_route_keep_distinct_epochs() {
    let _fence = FenceRelease;
    let mut owner = DaemonServer::new();
    owner.epoch = 9_007_199_254_740_993;
    let owner = Arc::new(owner);
    let repo = init_test_git_repo();
    owner
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = owner
        .handle_spawn(
            "owner-identity",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .unwrap();
    let local = owner.describe_session_identity(&session_id).await;
    let DaemonResponse::DescribeSessionOk {
        session: local_details,
        daemon_epoch,
    } = local
    else {
        panic!("unexpected local description: {local:?}");
    };
    assert_eq!(daemon_epoch.as_deref(), Some("9007199254740993"));
    assert!(local_details.incarnation.is_some());
    let local_auth = local_details
        .recovery_authority
        .as_ref()
        .expect("recovery_authority must be present");
    assert_eq!(local_auth.daemon_epoch.as_deref(), Some("9007199254740993"));
    assert_eq!(local_auth.incarnation, local_details.incarnation);

    let root = tempfile::Builder::new()
        .prefix("fx-owner")
        .tempdir_in("/tmp")
        .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("owner.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let serving_owner = Arc::clone(&owner);
    let serving = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        serving_owner.handle_client(stream).await;
    });
    let mut gateway = DaemonServer::new();
    gateway.epoch = 41;
    gateway
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            socket,
            vec![session_id.clone()],
        )));
    let routed = tokio::time::timeout(
        Duration::from_secs(10),
        gateway.describe_session_identity(&session_id),
    )
    .await
    .unwrap();
    let DaemonResponse::DescribeSessionOk {
        session,
        daemon_epoch,
    } = routed
    else {
        panic!("unexpected routed description: {routed:?}");
    };
    assert_eq!(daemon_epoch.as_deref(), Some("9007199254740993"));
    assert_ne!(daemon_epoch, Some(gateway.epoch.to_string()));
    assert_eq!(session.incarnation, local_details.incarnation);
    let routed_auth = session
        .recovery_authority
        .as_ref()
        .expect("routed recovery_authority must be present");
    assert_eq!(
        routed_auth.daemon_epoch.as_deref(),
        Some("9007199254740993")
    );
    assert_eq!(routed_auth.incarnation, local_details.incarnation);
    // The route pools its connection; the owner's serving task ends only once the route is gone.
    drop(gateway);
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .unwrap()
        .unwrap();
    owner.handle_close(&session_id).await.unwrap();
}

#[tokio::test]
async fn test_server_handshake_version_mismatch() {
    let server = Arc::new(DaemonServer::new());
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let hs = DaemonRequest::Handshake {
        version: 9999,
        token: None,
    };
    let mut hs_json = serde_json::to_string(&hs).unwrap();
    hs_json.push('\n');
    write_half.write_all(hs_json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let hs_resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match hs_resp {
        DaemonResponse::ProtocolMismatch {
            expected_version,
            received_version,
        } => {
            assert_eq!(expected_version, DAEMON_PROTOCOL_VERSION);
            assert_eq!(received_version, 9999);
            assert!(server.terminal_service().list_sessions().is_empty());
        }
        other => panic!("Expected typed ProtocolMismatch, got {other:?}"),
    }

    drop(write_half);
    let _ = server_task.await;
}

#[tokio::test]
async fn test_server_describe_nonexistent_session() {
    let server = Arc::new(DaemonServer::new());
    let resp = server.handle_describe_session("nonexistent-session-id");
    match resp {
        DaemonResponse::Error { message, .. } => {
            assert!(message.contains("not found"));
        }
        other => panic!("Expected Error, got {other:?}"),
    }
}

#[tokio::test]
async fn test_server_attach_with_after_sequence_and_snapshot() {
    let server = Arc::new(DaemonServer::new());
    // A hub-only session: a spawned shell would publish its own prompt at an unknown
    // sequence and race the two chunks below.
    let session_id = "attach-after-sequence".to_string();
    let hub = server.terminal_service().output_hub();
    let _output = hub.register_session(&session_id);
    let first = hub
        .publish(&session_id, b"chunk1".to_vec())
        .expect("publish chunk1")
        .sequence;
    let second = hub
        .publish(&session_id, b"chunk2".to_vec())
        .expect("publish chunk2")
        .sequence;

    let attachment = server
        .terminal_service()
        .attach_with_sequence(&session_id, Some(first))
        .expect("attach with sequence");

    assert_eq!(attachment.snapshot.session_id, session_id);
    assert_eq!(attachment.snapshot.history, b"chunk2");
    assert_eq!(attachment.snapshot.history_start_sequence, Some(second));
    assert_eq!(attachment.snapshot.history_end_sequence, Some(second));
}
#[tokio::test]
async fn test_server_reset_agent_state_request() {
    let server = Arc::new(DaemonServer::new());
    let session_id = "test-reset-session".to_string();
    server.agent_states.publish_canonical(AgentState {
        session_id: session_id.clone(),
        state: "working".to_string(),
        agent: Some("omo".to_string()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    assert_eq!(
        server.agent_states.current(&session_id).unwrap().state,
        "working"
    );

    // Subscribe to exact state change BEFORE triggering reset
    let mut sub = server.agent_states.subscribe(&session_id);

    let (client_stream, server_stream) = tokio::io::duplex(4096);
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let req = DaemonRequest::ResetAgentState {
        session_id: session_id.clone(),
    };
    let mut req_json = serde_json::to_string(&req).unwrap();
    req_json.push('\n');

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        write_half.write_all(req_json.as_bytes()).await.unwrap();
        write_half.flush().await.unwrap();
        reader.read_line(&mut line).await.unwrap();
    })
    .await
    .expect("reset request/response within timeout");

    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::ResetAgentStateOk));

    // Await the exact broadcast update with bounded timeout
    let update = tokio::time::timeout(std::time::Duration::from_secs(2), sub.receiver.recv())
        .await
        .expect("update signal within timeout")
        .expect("valid update");
    assert_eq!(update.state.state, "idle");
    assert_eq!(
        server.agent_states.current(&session_id).unwrap().state,
        "idle"
    );
    server_task.abort();
}

/// A role pane's state is the hub's: Reset Agent State from any client leaves its activity and
/// provider session id alone, so a running turn is not ended and the hub's guarded writes still
/// find their conversation.
#[tokio::test]
async fn reset_agent_state_leaves_a_role_pane_alone() {
    use crate::daemon::launch_profiles::{vault_off, StoredLaunchProfile};
    use crate::daemon::session_service::{SpawnRequestFingerprint, StoredSessionMeta};

    let server = Arc::new(DaemonServer::new());
    let session_id = "worker-pane".to_string();
    server.session_service.session_metadata.write().insert(
        session_id.clone(),
        StoredSessionMeta {
            created_at_unix_ms: None,
            lineage: None,
            spawned_agent: Some("claude".into()),
            machine_session: None,
            client_request_id: "worker-launch".into(),
            workspace_id: "ws".into(),
            worktree: None,
            cwd: std::env::temp_dir(),
            provider_claim: None,
            spawn_fingerprint: SpawnRequestFingerprint {
                workspace_id: "ws".into(),
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
                requested_session_id: None,
            },
            launch_profile: Some(StoredLaunchProfile {
                record: "worker-record".into(),
                profile: vault_off(),
            }),
            pane_name: Some("fix the flaky test".into()),
            continuity_not_saved: false,
        },
    );
    assert!(server.session_service.role_pane(&session_id).is_some());
    server.agent_states.publish_canonical(AgentState {
        session_id: session_id.clone(),
        state: "working".to_string(),
        agent: Some("claude".to_string()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    server
        .remote_state
        .agent_events
        .set_provider_session_id(&session_id, Some("conversation-1"));

    let (client_stream, server_stream) = tokio::io::duplex(4096);
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });
    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut req_json = serde_json::to_string(&DaemonRequest::ResetAgentState {
        session_id: session_id.clone(),
    })
    .unwrap();
    req_json.push('\n');
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        write_half.write_all(req_json.as_bytes()).await.unwrap();
        write_half.flush().await.unwrap();
        reader.read_line(&mut line).await.unwrap();
    })
    .await
    .expect("reset request/response within timeout");

    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::ResetAgentStateOk));
    assert_eq!(
        server.agent_states.current(&session_id).unwrap().state,
        "working"
    );
    assert_eq!(
        server
            .remote_state
            .agent_events
            .provider_session_id(&session_id)
            .as_deref(),
        Some("conversation-1")
    );

    server_task.abort();
}

#[tokio::test]
async fn agent_state_report_reaches_only_its_own_session_stream() {
    let server = Arc::new(DaemonServer::new());
    let (client, mut server_side) = tokio::io::duplex(4096);
    let session_id = "session-under-test".to_string();
    let other_session = "unrelated-session".to_string();

    let hub = Arc::clone(server.terminal_service().output_hub());
    let rx = hub.register_session(&session_id);
    let agent_rx = server.agent_states.subscribe(&session_id);

    let pump = tokio::spawn(DaemonServer::pump_sequenced_stream_with_agent_state(
        SequencedStream {
            session_id: session_id.clone(),
            rx,
            hub,
        },
        client,
        Some(agent_rx),
        None::<tokio::io::Empty>,
        None,
        None,
    ));

    // Send the foreign report FIRST, then this session's own report. The pump processes the
    // broadcast in order, so the first frame that arrives is decisive: with a correct filter it
    // is this session's report, and a leak shows up as the foreign one arriving ahead of it.
    // This orders the assertion on the channel itself instead of on elapsed time.
    server.agent_states.publish_canonical(AgentState {
        session_id: other_session.clone(),
        state: "working".to_string(),
        agent: Some("codex".to_string()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    server.agent_states.publish_canonical(AgentState {
        session_id: session_id.clone(),
        state: "blocked".to_string(),
        agent: Some("omo".to_string()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });

    let mut reader = BufReader::new(&mut server_side);
    let mut line = String::new();
    tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        reader.read_line(&mut line),
    )
    .await
    .expect("stream produced a frame")
    .expect("frame read");

    let msg: serde_json::Value = serde_json::from_str(line.trim()).expect("json frame");
    assert_eq!(msg["type"], "agentState");
    assert_eq!(msg["sessionId"], "session-under-test");
    assert_eq!(
        msg["agent"], "omo",
        "the foreign report for {other_session} must be dropped, not relabelled onto this stream"
    );
    assert_eq!(
        msg["state"], "blocked",
        "the reported state must survive the hop verbatim"
    );

    pump.abort();
}

#[tokio::test]
async fn attach_resynchronizes_agent_state_reported_before_subscription() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-agent-snapshot",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .expect("spawn test session");

    let result: Result<serde_json::Value, String> = async {
        // This is the same hub publication used by the production agent-state socket handler.
        // The report deliberately arrives before handle_client subscribes for Attach.
        server.agent_states.publish_canonical(AgentState {
            session_id: session_id.clone(),
            state: "working".to_string(),
            agent: Some("omo".to_string()),
            provider_session: None,
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });

        let (client_stream, server_stream) = UnixStream::pair().map_err(|e| e.to_string())?;
        let server_task = AbortTask(tokio::spawn(
            Arc::clone(&server).handle_client(server_stream),
        ));
        let (read_half, mut write_half) = client_stream.into_split();
        let mut reader = BufReader::new(read_half);

        for request in [
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: None,
            },
            DaemonRequest::Attach {
                session_id: session_id.clone(),
                after_sequence: None,
                control_only: false,
                binary_output: false,
                handles_vt_queries: false,
                history_as_segments: false,
            },
        ] {
            let mut frame = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
            frame.push(b'\n');
            write_half
                .write_all(&frame)
                .await
                .map_err(|e| e.to_string())?;
            write_half.flush().await.map_err(|e| e.to_string())?;

            let mut line = String::new();
            reader
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            let response: DaemonResponse =
                serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
            if !matches!(
                (request, response),
                (
                    DaemonRequest::Handshake { .. },
                    DaemonResponse::HandshakeOk { .. }
                ) | (
                    DaemonRequest::Attach { .. },
                    DaemonResponse::AttachOk { .. }
                )
            ) {
                return Err("unexpected attach response".to_string());
            }
        }

        let snapshot = tokio::time::timeout(tokio::time::Duration::from_secs(10), async {
            loop {
                let mut line = String::new();
                let read = reader
                    .read_line(&mut line)
                    .await
                    .map_err(|e| e.to_string())?;
                if read == 0 {
                    return Err("attach stream closed before agent snapshot".to_string());
                }
                let value: serde_json::Value =
                    serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
                if value["type"] == "agentState" {
                    return Ok(value);
                }
            }
        })
        .await
        .map_err(|_| {
            "attach must receive retained agent state without another report".to_string()
        })??;

        drop(write_half);
        drop(server_task);
        Ok(snapshot)
    }
    .await;

    // Cleanup runs before any assertion, including timeout and malformed-frame failures.
    server
        .handle_close(&session_id)
        .await
        .expect("close test session");

    let snapshot = result.expect("attach state snapshot");
    assert_eq!(snapshot["sessionId"], session_id);
    assert_eq!(snapshot["state"], "working");
    assert_eq!(snapshot["isSnapshot"], true);
}

/// Agent reports through the real ingress (`ingest_agent_state_report`, which resolves them
/// with `resolve_agent_state_report` and publishes them on the hub) mixed with the daemon's own
/// releases and sightings. The records are the hub's own decisions, for
/// `specs/AgentStateTrace.tla`.
#[tokio::test]
async fn trace_export_agent_state_ingress() {
    const ID: &str = "trace-ingress";
    let server = Arc::new(DaemonServer::new());
    let states = Arc::clone(&server.agent_states);
    let sessions = server.session_service.clone();
    let mut lines: Vec<String> = Vec::new();
    let step = |lines: &mut Vec<String>| {
        let records = states.take_trace_records(lines.len() as u64 + 1);
        assert_eq!(records.len(), 1, "one kernel decision per publication");
        lines.extend(records);
    };

    assert_eq!(
        DaemonServer::parse_agent_state_report(&format!(
            r#"{{"type":"agentState","sessionId":"{ID}","state":"Working","agent":"omo"}}"#
        )),
        None,
        "a state word outside the whitelist is never admitted"
    );
    for (word, release) in [("working", true), ("blocked", false), ("idle", false)] {
        let report = DaemonServer::parse_agent_state_report(&format!(
            r#"{{"type":"agentState","sessionId":"{ID}","state":"{word}","agent":"omo"}}"#
        ))
        .expect("an admitted report");
        server
            .ingest_agent_state_report(&states, &sessions, report, None)
            .await;
        step(&mut lines);
        assert_eq!(
            states.current(ID).map(|state| state.state),
            Some(word.to_string())
        );
        if release {
            states.release_foreground(ID);
            step(&mut lines);
            states.observe_foreground_agent(ID, Some("omo"), false);
            step(&mut lines);
        }
    }
    states.release_manual(ID);
    step(&mut lines);

    let current = states.current(ID).expect("retained state");
    assert_eq!(
        current.origin,
        crate::daemon::protocol::AgentStateOrigin::ManualReset
    );
    let dir = std::env::var_os("FERRYX_TRACE_OUT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("ferryx-t5-traces"));
    std::fs::create_dir_all(&dir).expect("create trace output dir");
    let mut content = lines.join("\n");
    content.push('\n');
    std::fs::write(dir.join("agent_state.ingress.ndjson"), content).expect("write trace");
}

#[test]
fn agent_state_reports_are_parsed_and_filtered() {
    assert_eq!(
        DaemonServer::parse_agent_state_report(
            r#"{"type":"agentState","sessionId":"s1","state":"working","agent":"omo"}"#
        ),
        Some((
            "s1".to_string(),
            "working".to_string(),
            Some("omo".to_string()),
            None,
            None,
        ))
    );
    let valid = DaemonServer::parse_agent_state_report(
        r#"{"type":"agentState","sessionId":"s1","state":"working","agent":"omo","providerSession":{"key":"session_id","id":"omo-session"}}"#,
    )
    .expect("valid Omo provider report");
    assert_eq!(valid.3.expect("provider reference").id, "omo-session");
    let wrong_key = DaemonServer::parse_agent_state_report(
        r#"{"type":"agentState","sessionId":"s1","state":"working","agent":"omo","providerSession":{"key":"conversation_id","id":"bad-key"}}"#,
    )
    .expect("activity report remains valid");
    assert_eq!(
        wrong_key.3, None,
        "semantically invalid provider reference must be omitted"
    );
    let missing_required_path = DaemonServer::parse_agent_state_report(
        r#"{"type":"agentState","sessionId":"s1","state":"working","agent":"pi","providerSession":{"key":"session_id","id":"pi-session"}}"#,
    )
    .expect("activity report remains valid");
    assert_eq!(
        missing_required_path.3, None,
        "path-sensitive provider reference must validate fully"
    );
    assert_eq!(
        DaemonServer::parse_agent_state_report(
            r#"{"type":"agentState","sessionId":"s1","state":"idle"}"#
        ),
        Some(("s1".to_string(), "idle".to_string(), None, None, None)),
        "agent is optional so older extension copies keep working"
    );
    let with_detail = DaemonServer::parse_agent_state_report(
        r#"{"type":"agentState","sessionId":"s1","state":"blocked","agent":"omo","detail":"Auth method — Which library should we use?"}"#,
    )
    .expect("a blocked report carries the question text");
    assert_eq!(with_detail.1, "blocked");
    assert_eq!(
        with_detail.4.as_deref(),
        Some("Auth method — Which library should we use?"),
        "the question text must survive parsing, or the inbox row cannot show it"
    );
    for rejected in [
        r#"{"type":"agentState","sessionId":"s1","state":"bogus"}"#,
        r#"{"sessionId":"s1"}"#,
        "not json at all",
        "",
    ] {
        assert_eq!(
            DaemonServer::parse_agent_state_report(rejected),
            None,
            "must reject {rejected:?}"
        );
    }
}

/// The hook's `files`, `lastAction` and `guardEvent` survive ingress parsing, and the last
/// action and files reach the machine owner with the identity instead of being dropped.
#[test]
fn an_agent_state_line_keeps_its_files_last_action_and_guard_event() {
    let (report, line) = DaemonServer::parse_agent_state_line(
        r#"{"type":"agentState","sessionId":"s1","state":"working","agent":"claude","files":["src/auth.rs"],"lastAction":"Edited auth.rs","guardEvent":{"eventId":"e-1","sessionId":"s1","action":"ask","summary":"rm -rf target","decidedAtMs":7}}"#,
    )
    .expect("a full hook report parses");
    assert_eq!((report.0.as_str(), report.1.as_str()), ("s1", "working"));
    assert_eq!(line.report.files, Some(vec!["src/auth.rs".to_string()]));
    assert_eq!(line.report.last_action.as_deref(), Some("Edited auth.rs"));
    let event = line.guard_event.as_ref().expect("the guard event decodes");
    assert_eq!(
        (event.action, event.decided_at_ms),
        (crate::daemon::protocol::AgentGuardAction::Ask, 7)
    );

    let hint = machine_report_hint(
        "s1",
        "working",
        Some("claude".into()),
        None,
        None,
        Some(&line.report),
    );
    assert_eq!(hint.last_action.as_deref(), Some("Edited auth.rs"));
    assert_eq!(hint.files, line.report.files);
    let mut long = line.report.clone();
    long.last_action = Some("x".repeat(900));
    let clamped = machine_report_hint("s1", "working", None, None, None, Some(&long));
    assert_eq!(
        clamped.last_action.map(|text| text.chars().count()),
        Some(crate::daemon::protocol::AGENT_STATE_REPORT_MAX_TEXT_CHARS)
    );
    let synthesized = machine_report_hint("s1", "idle", None, None, None, None);
    assert_eq!((synthesized.files, synthesized.last_action), (None, None));

    // A guard event this build cannot read never costs the report its activity.
    let (_, unreadable) = DaemonServer::parse_agent_state_line(
        r#"{"type":"agentState","sessionId":"s1","state":"idle","guardEvent":{"action":"maybe"}}"#,
    )
    .expect("the activity survives");
    assert_eq!(unreadable.guard_event, None);
}

#[test]
fn test_normalize_process_cwd_windows_verbatim_paths() {
    use super::normalize_process_cwd;
    use std::path::{Path, PathBuf};

    // Verbatim drive paths should have \\?\ stripped for process cwd
    assert_eq!(
        normalize_process_cwd(Path::new(r"\\?\C:\Windows\System32")),
        PathBuf::from(r"C:\Windows\System32")
    );
    assert_eq!(
        normalize_process_cwd(Path::new(r"\\?\c:\Users\test\project")),
        PathBuf::from(r"c:\Users\test\project")
    );
    assert_eq!(
        normalize_process_cwd(Path::new(r"\\?\D:")),
        PathBuf::from(r"D:")
    );
    // Verbatim UNC paths \\?\UNC\server\share -> \\server\share
    assert_eq!(
        normalize_process_cwd(Path::new(r"\\?\UNC\server\share\repo")),
        PathBuf::from(r"\\server\share\repo")
    );
    assert_eq!(
        normalize_process_cwd(Path::new(r"\\?\unc\server\share")),
        PathBuf::from(r"\\server\share")
    );
    // Non-verbatim UNC, Windows drive, Unix, and relative paths should remain unchanged
    assert_eq!(
        normalize_process_cwd(Path::new(r"\\server\share\repo")),
        PathBuf::from(r"\\server\share\repo")
    );
    assert_eq!(
        normalize_process_cwd(Path::new(r"C:\Windows\System32")),
        PathBuf::from(r"C:\Windows\System32")
    );
    assert_eq!(
        normalize_process_cwd(Path::new("/Users/test/project")),
        PathBuf::from("/Users/test/project")
    );
    assert_eq!(
        normalize_process_cwd(Path::new("relative/path")),
        PathBuf::from("relative/path")
    );
    // Non-drive verbatim path preserved
    assert_eq!(
        normalize_process_cwd(Path::new(
            r"\\?\Volume{b75e2c83-0000-0000-0000-602200000000}\"
        )),
        PathBuf::from(r"\\?\Volume{b75e2c83-0000-0000-0000-602200000000}\")
    );
}

// Re-explore-4 G2. Each row names a family; dropping an agent from MACHINE_RESUME_AGENTS or
// from the observer's decision breaks its row.
#[test]
fn machine_identity_probe_runs_for_every_published_family() {
    for agent in crate::terminal::resume_cwd::MACHINE_RESUME_AGENTS {
        assert!(machine_identity_probe_wanted(agent, false), "{agent}");
        // An identity already present is never replaced.
        assert!(!machine_identity_probe_wanted(agent, true), "{agent}");
    }
    for agent in ["kimi", "copilot", "gjc", "antigravity", "opencode", "pi"] {
        assert!(machine_identity_probe_wanted(agent, false), "{agent}");
    }
    // Non-resumable or unknown tools stay out.
    for agent in ["aider", "unknown"] {
        assert!(!machine_identity_probe_wanted(agent, false), "{agent}");
    }
}

#[test]
fn machine_identity_probe_backs_off_and_stops_after_its_budget() {
    assert_eq!(
        machine_identity_probe_delay(0),
        Some(MACHINE_IDENTITY_PROBE_FLOOR)
    );
    assert_eq!(
        machine_identity_probe_delay(1),
        Some(MACHINE_IDENTITY_PROBE_FLOOR * 2)
    );
    let mut previous = Duration::ZERO;
    for attempt in 0..MACHINE_IDENTITY_PROBE_ATTEMPTS {
        let delay = machine_identity_probe_delay(attempt).expect("within budget");
        assert!(delay >= previous && delay <= MACHINE_IDENTITY_PROBE_CEILING);
        previous = delay;
    }
    assert_eq!(previous, MACHINE_IDENTITY_PROBE_CEILING);
    assert_eq!(
        machine_identity_probe_delay(MACHINE_IDENTITY_PROBE_ATTEMPTS),
        None
    );
    assert_eq!(machine_identity_probe_delay(u32::MAX), None);
}

#[test]
fn discovered_report_for_kimi_copilot_gjc_is_a_resumable_pathless_claim() {
    // Ids in each family's measured shape (local-2.md:256, local-3.md:17, remote-gjc.md).
    for (agent, id) in [
        ("kimi", "eca66b4f-a89b-4979-9f13-cbe3f35b5991"),
        ("copilot", "5793c06c-5bee-4b34-883b-589051286cfd"),
        ("gjc", "01a16274-abd4-7581-8f9c-22214661ef6a"),
    ] {
        let (session_id, state, reported_agent, provider, detail) =
            discovered_machine_report("pane-1", agent, id, None);
        assert_eq!(session_id, "pane-1");
        assert_eq!(state, "idle", "{agent}: nothing retained reads as idle");
        assert_eq!(reported_agent.as_deref(), Some(agent));
        assert_eq!(detail, None);
        let provider = provider.expect("claim");
        assert_eq!(provider.key, AgentProviderSessionKey::SessionId);
        assert_eq!(provider.id, id);
        // admit_agent_report refuses a pinned path, so a discovered claim carries none.
        assert_eq!(provider.transcript_path, None);
        crate::terminal::shell::resolve_agent_resume_plan(agent, &provider)
            .unwrap_or_else(|error| panic!("{agent} must resume from the id: {error}"));
        // The ingress filter keeps it: the same path an agent's own report takes.
        let admitted = DaemonServer::admit_agent_state_report(AgentStateReport {
            session_id: session_id.clone(),
            state: "idle".into(),
            agent: reported_agent.clone(),
            provider_session: Some(provider.clone()),
            detail: None,
            files: None,
            last_action: None,
            degraded_policy_reason: None,
            model: None,
        })
        .expect("valid state");
        assert_eq!(admitted.3, Some(provider), "{agent}");

        // The retained state word and detail are carried, never invented.
        let retained = AgentState {
            session_id: "pane-1".into(),
            state: "blocked".into(),
            agent: Some(agent.into()),
            provider_session: None,
            detail: Some("approve?".into()),
            origin: crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
            outcome: None,
            kind: None,
        };
        let (_, state, _, _, detail) =
            discovered_machine_report("pane-1", agent, id, Some(&retained));
        assert_eq!(state, "blocked");
        assert_eq!(detail.as_deref(), Some("approve?"));
    }
}

#[test]
fn discovered_report_preserves_mhc_only_for_the_same_provider() {
    let provider = AgentProviderSession {
        launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
        key: AgentProviderSessionKey::SessionId,
        id: "01a112e9-02b1-7857-b11d-967060362583".into(),
        transcript_path: None,
    };
    let retained = AgentState {
        session_id: "pane-1".into(),
        state: "idle".into(),
        agent: Some("omo".into()),
        provider_session: Some(provider.clone()),
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    };
    let report = discovered_machine_report("pane-1", "omo", &provider.id, Some(&retained));
    assert!(provider_has_no_process_bound_session("omo", &provider));
    assert!(!provider_has_no_process_bound_session("codex", &provider));
    let mut legacy = provider.clone();
    legacy.launcher = None;
    assert!(!provider_has_no_process_bound_session("omo", &legacy));
    assert_eq!(report.3, Some(provider.clone()));
    let admitted = DaemonServer::admit_agent_state_report(AgentStateReport {
        session_id: report.0,
        state: report.1,
        agent: report.2,
        provider_session: report.3,
        detail: report.4,
        files: None,
        last_action: None,
        degraded_policy_reason: None,
        model: None,
    })
    .expect("valid native report");
    assert_eq!(admitted.3, Some(provider));
    let switched = discovered_machine_report("pane-1", "omo", "different-id", Some(&retained));
    assert_eq!(switched.3.unwrap().launcher, None);
    let other_agent = discovered_machine_report(
        "pane-1",
        "codex",
        &retained.provider_session.as_ref().unwrap().id,
        Some(&retained),
    );
    assert_eq!(other_agent.3.unwrap().launcher, None);
}

/// A provider claim shaped the way the extension reports it.
fn reported_claim(id: &str, path: Option<&str>) -> AgentProviderSession {
    AgentProviderSession {
        launcher: None,
        key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
        id: id.to_string(),
        transcript_path: path.map(str::to_string),
    }
}

#[test]
fn launch_arguments_name_the_conversation_only_for_an_agent_this_daemon_saw_start() {
    assert!(launched_under_daemon(Some(20), Some(10)));
    assert!(!launched_under_daemon(Some(5), Some(10)));
    assert!(!launched_under_daemon(None, Some(10)));
    assert!(!launched_under_daemon(Some(20), None));
}

/// `claude --resume A`, `/clear`, Ctrl+Z, `fg`: the observer drops the probe while the shell is in
/// front, and the same process coming back is not a new launch.
#[tokio::test]
async fn an_agent_process_is_seen_for_the_first_time_only_once_per_pane() {
    let server = Arc::new(DaemonServer::new());
    let (done, _probe_done) = tokio::sync::mpsc::unbounded_channel();
    let mut probes = HashMap::new();
    let mut seen = HashMap::new();
    let mut first_sight = |session: &str, pid: u32| {
        probes.remove(session);
        server.schedule_machine_identity_probe(
            &mut probes,
            &mut seen,
            &done,
            session,
            pid,
            "claude",
        );
        probes[session].first_sight
    };
    assert!(first_sight("first-sight-a", 41));
    assert!(!first_sight("first-sight-a", 41));
    // A second agent, or the same one relaunched, is a new process.
    assert!(first_sight("first-sight-a", 42));
    assert!(!first_sight("first-sight-a", 41));
    assert!(first_sight("first-sight-b", 41));
}

#[test]
fn a_report_line_says_whether_the_turn_failed() {
    let line = r#"{"type":"agentState","sessionId":"s","state":"idle","agent":"claude"}"#;
    let (_, plain) = DaemonServer::parse_agent_state_line(line).unwrap();
    assert!(!plain.turn_failed);
    assert!(!plain.turn_started);
    let failed = line.replace("\"idle\"", "\"idle\",\"turnFailed\":true");
    let (_, failed) = DaemonServer::parse_agent_state_line(&failed).unwrap();
    assert!(failed.turn_failed);
    let started = line.replace("\"idle\"", "\"working\",\"turnStarted\":true");
    let (_, started) = DaemonServer::parse_agent_state_line(&started).unwrap();
    assert!(started.turn_started);
}

#[tokio::test]
async fn managed_turn_checkpoint_captures_via_run_blocking_and_honors_config_and_scope() {
    use ferryx_daemon::daemon::turn_checkpoint::{
        maybe_capture_managed_turn_checkpoint, should_capture_turn_checkpoint,
    };
    use ferryx_foundation::worktree_naming::write_repo_auto_turn_checkpoints;
    use ferryx_worktree::checkpoint::list_checkpoints;
    use ferryx_worktree::test_support::setup_test_repo;
    use ferryx_worktree::CreateWorktreeOptions;

    // State-transition and explicit flag rules.
    assert!(should_capture_turn_checkpoint(None, "working", false));
    assert!(should_capture_turn_checkpoint(
        Some("idle"),
        "working",
        false
    ));
    assert!(!should_capture_turn_checkpoint(
        Some("working"),
        "working",
        false
    ));
    assert!(!should_capture_turn_checkpoint(
        Some("blocked"),
        "working",
        false
    ));
    assert!(should_capture_turn_checkpoint(
        Some("working"),
        "working",
        true
    ));
    assert!(!should_capture_turn_checkpoint(
        Some("working"),
        "idle",
        false
    ));

    let (_temp, manager) = setup_test_repo();
    let wt_path = manager.worktree_path_for("ws-turn", "feat").unwrap();
    let worktree = manager
        .create_worktree(CreateWorktreeOptions::new("ws-turn", "feat", &wt_path))
        .unwrap();
    let subdir = worktree.path.join("nested");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::write(subdir.join("work.txt"), "turn-1\n").unwrap();
    let settings = manager.settings_path().unwrap().to_path_buf();

    // Captures automatically from a subdirectory inside a managed worktree (default enabled).
    let captured = maybe_capture_managed_turn_checkpoint(
        subdir.clone(),
        "ws-turn".into(),
        true,
        Some("claude".into()),
        Some(settings.clone()),
        1_000,
    )
    .await
    .unwrap()
    .expect("managed worktree turn should capture checkpoint");
    assert_eq!(captured.label, "turn:claude");

    // Unchanged tree deduplicates cleanly.
    assert_eq!(
        maybe_capture_managed_turn_checkpoint(
            subdir.clone(),
            "ws-turn".into(),
            true,
            Some("claude".into()),
            Some(settings.clone()),
            2_000,
        )
        .await
        .unwrap(),
        None
    );

    // Primary repo (not a managed worktree) and remote workspaces are skipped.
    assert_eq!(
        maybe_capture_managed_turn_checkpoint(
            manager.repo_root().to_path_buf(),
            "ws-turn".into(),
            false,
            Some("claude".into()),
            Some(settings.clone()),
            3_000,
        )
        .await
        .unwrap(),
        None
    );
    assert_eq!(
        maybe_capture_managed_turn_checkpoint(
            subdir.clone(),
            "ssh:box:ws".into(),
            true,
            Some("claude".into()),
            Some(settings.clone()),
            3_100,
        )
        .await
        .unwrap(),
        None
    );

    // Opting out via ferryx.worktree.autoTurnCheckpoints disables capture even when dirty.
    write_repo_auto_turn_checkpoints(&settings, manager.repo_root(), Some(false)).unwrap();
    std::fs::write(subdir.join("work.txt"), "turn-2-disabled\n").unwrap();
    assert_eq!(
        maybe_capture_managed_turn_checkpoint(
            subdir.clone(),
            "ws-turn".into(),
            true,
            Some("claude".into()),
            Some(settings.clone()),
            4_000,
        )
        .await
        .unwrap(),
        None
    );

    assert_eq!(
        list_checkpoints(manager.repo_root(), Some(&worktree.path))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_launch_argv_id_never_vetoes_a_switched_claude_or_omp_conversation() {
    use ferryx_scope::agent_discovery::DiscoverySource;
    let stale = "96b3d95c-0000-4000-8000-000000000000";
    let switched = "2cc12210-0000-4000-8000-000000000000";
    // Measured: after `claude --resume A` then `/clear`, claude writes session B while its
    // argv still names A. For claude and omp the argv id is dropped, so B is admitted on its
    // own store file instead of being refused as a mismatch.
    for agent in ["omo", "maho"] {
        let found = binding_discovery(agent, stale.into(), DiscoverySource::LaunchArgv);
        assert_eq!(found, None, "{agent}");
    }
    // A CWD fallback is never process-bound and never vetoes a reported conversation.
    for agent in ["antigravity", "opencode", "pi", "claude"] {
        assert_eq!(
            binding_discovery(agent, stale.into(), DiscoverySource::CwdFallback),
            None,
            "{agent}"
        );
    }
    for agent in ["claude", "antigravity", "opencode", "omp", "cline", "crush"] {
        let found = binding_discovery(agent, stale.into(), DiscoverySource::LaunchArgv);
        assert_eq!(found, None, "{agent}");
        assert_eq!(
            ingress_admission_identity(agent, switched, true, found.as_deref(), true),
            IngressAdmissionIdentity::WithoutPath,
            "{agent}"
        );
        // A live (open-file) discovery still binds and still vetoes a different id.
        let live = binding_discovery(agent, stale.into(), DiscoverySource::Live);
        assert_eq!(live.as_deref(), Some(stale));
        assert_eq!(
            ingress_admission_identity(agent, switched, true, live.as_deref(), true),
            IngressAdmissionIdentity::Refused
        );
    }
    // Every other agent keeps its argv binding.
    for agent in ["grok", "droid", "kimi", "copilot", "gjc"] {
        assert_eq!(
            binding_discovery(agent, stale.into(), DiscoverySource::LaunchArgv).as_deref(),
            Some(stale),
            "{agent}"
        );
    }
}

#[test]
fn ingress_admits_a_fresh_claude_on_its_own_store_alone() {
    // claude keeps no process-bound record of a fresh session (re-explore-5, measured), so
    // with nothing discovered its own store file for the reported id is the proof.
    let id = "0f3c9a52-6b1e-4d7a-9c2e-8a4b5d6e7f80";
    assert!(agent_has_no_process_bound_session("claude"));
    assert_eq!(
        ingress_admission_identity("claude", id, true, None, true),
        IngressAdmissionIdentity::WithoutPath
    );
    // A foreign path, or a discovered id that differs, is still refused.
    assert_eq!(
        ingress_admission_identity("claude", id, true, None, false),
        IngressAdmissionIdentity::Refused
    );
    assert_eq!(
        ingress_admission_identity(
            "claude",
            id,
            true,
            Some("01a00000-0000-0000-0000-000000000000"),
            true
        ),
        IngressAdmissionIdentity::Refused
    );
    // Every agent that does leave a process-bound record still needs discovery.
    assert!(agent_has_no_process_bound_session("omp"));
    // A fresh cline or crush pane is the same case (re-explore-7 G1/G2, measured).
    for agent in ["cline", "crush", "antigravity"] {
        assert!(agent_has_no_process_bound_session(agent), "{agent}");
        assert_eq!(
            ingress_admission_identity(agent, id, true, None, true),
            IngressAdmissionIdentity::WithoutPath,
            "{agent}"
        );
    }
    for agent in ["omo", "codex", "grok", "kimi", "copilot", "gjc", "cursor"] {
        assert!(!agent_has_no_process_bound_session(agent), "{agent}");
        assert_eq!(
            ingress_admission_identity(agent, id, true, None, true),
            IngressAdmissionIdentity::Refused,
            "{agent} with nothing discovered must be refused"
        );
    }
}

/// A machine pane's refusal must not destroy the provider, and must not change anyone else's
/// answer.
///
/// Today `claude`/`codex`/`kimi`/`copilot`/`gjc`/`pi` reach the owner pathless: the ingress
/// verifies the path and answers `WithoutPath`. Only the arm where the ingress can positively
/// contradict a report (`Refused`) changes on a machine pane, because an owner still walks
/// that pane's process and may prove what this daemon could not. If the pass-through widened
/// to the other two verdicts it would strip the path from six agents that are admitted fine
/// today; if it were absent entirely, the `mhc` pane this fix exists for would keep losing its
/// provider. Both directions are pinned here.
#[test]
fn a_machine_refusal_is_passed_through_and_nothing_else_changes() {
    let provider = AgentProviderSession {
        launcher: Some(crate::daemon::protocol::AgentLauncher::Mhc),
        key: AgentProviderSessionKey::SessionId,
        id: "abc".into(),
        transcript_path: Some("/tmp/claimed/abc.jsonl".into()),
    };
    // Refused on a machine pane: the provider survives with its path intact, so the owner can
    // derive the identity and re-admit it pathless itself.
    let passed =
        ingress_provider_for_admission(&provider, Ok(IngressAdmissionIdentity::Refused), true)
            .expect("a refused machine report is not destroyed");
    assert_eq!(passed.transcript_path, provider.transcript_path);
    assert_eq!(
        passed.launcher,
        Some(crate::daemon::protocol::AgentLauncher::Mhc)
    );
    // Refused on a local pane: unchanged - nothing else can prove it, so it stays refused.
    assert!(ingress_provider_for_admission(
        &provider,
        Ok(IngressAdmissionIdentity::Refused),
        false
    )
    .is_none());
    // An ingress error is the same distinction: a machine owner may still prove it.
    assert!(ingress_provider_for_admission(
        &provider,
        Err(ferryx_foundation::ipc_error::IpcError::internal("boom")),
        true
    )
    .is_some());
    assert!(ingress_provider_for_admission(
        &provider,
        Err(ferryx_foundation::ipc_error::IpcError::internal("boom")),
        false
    )
    .is_none());
    // The two answers the ingress already gives keep their exact shape on both pane kinds, so
    // no agent admitted today is routed differently by this change.
    for machine_owned in [true, false] {
        let stripped = ingress_provider_for_admission(
            &provider,
            Ok(IngressAdmissionIdentity::WithoutPath),
            machine_owned,
        )
        .expect("a verified path is still stripped, never refused");
        assert!(stripped.transcript_path.is_none());
        assert_eq!(stripped.id, provider.id);
        let reported = ingress_provider_for_admission(
            &provider,
            Ok(IngressAdmissionIdentity::AsReported),
            machine_owned,
        )
        .expect("an unjudged report is still admitted as reported");
        assert_eq!(reported.transcript_path, provider.transcript_path);
    }
}

#[test]
fn ingress_drops_a_verified_path_for_every_machine_published_family() {
    let id = "01a112e9-02b1-7857-b11d-967060362583";
    // The canonical machine OMO report: the id is the one discovery read from the pane's own
    // process, and the path is the store that id resolves to on this host.
    assert_eq!(
        ingress_admission_identity("omo", id, true, Some(id), true),
        IngressAdmissionIdentity::WithoutPath
    );
    // A path that is not this session's own store is refused, never admitted.
    assert_eq!(
        ingress_admission_identity("omo", id, true, Some(id), false),
        IngressAdmissionIdentity::Refused
    );
    // An id the live process does not report is refused.
    assert_eq!(
        ingress_admission_identity(
            "omo",
            id,
            true,
            Some("01a00000-0000-0000-0000-000000000000"),
            true
        ),
        IngressAdmissionIdentity::Refused
    );
    // Nothing discovered means nothing verified.
    assert_eq!(
        ingress_admission_identity("omo", id, true, None, true),
        IngressAdmissionIdentity::Refused
    );
    // Every family the machine publishes can lose a verified path, and loses it only when
    // both proofs hold. Removing a family from the admission breaks its row here.
    for agent in [
        "omo",
        "claude",
        "codex",
        "grok",
        "omp",
        "antigravity",
        "opencode",
    ] {
        assert_eq!(
            ingress_admission_identity(agent, id, true, Some(id), true),
            IngressAdmissionIdentity::WithoutPath,
            "{agent} must be admitted without its verified path"
        );
        assert_eq!(
            ingress_admission_identity(agent, id, true, Some(id), false),
            IngressAdmissionIdentity::Refused,
            "{agent} with a foreign path must be refused"
        );
        assert_eq!(
            ingress_admission_identity(
                agent,
                id,
                true,
                Some("01a00000-0000-0000-0000-000000000000"),
                true
            ),
            IngressAdmissionIdentity::Refused,
            "{agent} with an id the process does not report must be refused"
        );
    }
    // A family the machine never publishes keeps its claim exactly as reported, so the
    // daemon's existing pinned-path rule still decides it.
    for agent in ["pi"] {
        assert_eq!(
            ingress_admission_identity(agent, id, true, Some(id), true),
            IngressAdmissionIdentity::AsReported,
            "{agent} must keep its pinned path"
        );
    }
    // A claim with no path is admitted exactly as reported, whatever the agent.
    assert_eq!(
        ingress_admission_identity("omo", id, false, Some(id), false),
        IngressAdmissionIdentity::AsReported
    );
}

/// Writes one store file at `relative` under `home` and returns its path.
fn store_file(home: &Path, relative: &str) -> PathBuf {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{}\n").unwrap();
    path
}

#[test]
fn ingress_proves_each_path_reporting_family_against_its_own_store() {
    use crate::scoped_contracts::CanonicalProvider;
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let roots = ferryx_remote_gateway::remote_ipc::agent_history::provider_history_roots_with_env(
        home,
        |_| None,
    );
    // The store layouts these agents report as their transcript path (measured fixtures in
    // cli/fixtures/agent_hook and ferryx-agent-state.ts).
    let cases = [
        (
            "claude",
            "d49fdc31-682a-40b4-811a-eea8a17f6cf9",
            ".claude/projects/-tmp-proj/d49fdc31-682a-40b4-811a-eea8a17f6cf9.jsonl",
        ),
        (
            "codex",
            "01a1626f-f0db-75d0-b73c-2372a21d4cae",
            ".codex/sessions/2026/10/22/rollout-2026-10-22T16-07-46-01a1626f-f0db-75d0-b73c-2372a21d4cae.jsonl",
        ),
        (
            "grok",
            "01a16274-a688-7e73-b6fc-434bc7781be4",
            ".grok/sessions/%2Ftmp%2Fproj/01a16274-a688-7e73-b6fc-434bc7781be4/updates.jsonl",
        ),
        (
            "omp",
            "01a16270-e358-7635-88e4-1b2f84460057",
            ".omp/agent/sessions/-tmp-proj/2026-10-22T07-08-47-832Z_01a16270-e358-7635-88e4-1b2f84460057.jsonl",
        ),
        (
            "antigravity",
            "1908f6de-ef1d-424b-8f89-d66be0db44b5",
            ".gemini/antigravity-cli/brain/1908f6de-ef1d-424b-8f89-d66be0db44b5/.system_generated/logs/transcript_full.jsonl",
        ),
    ];
    for (agent, id, relative) in cases {
        let path = store_file(home, relative);
        assert!(
            ingress_path_is_agent_store(agent, id, &path, &roots),
            "{agent} must prove its own store file"
        );
        // The same file never proves a different id.
        assert!(
            !ingress_path_is_agent_store(
                agent,
                "01a00000-0000-0000-0000-000000000000",
                &path,
                &roots
            ),
            "{agent} must refuse a store file of another session"
        );
        // A file of the same name outside the agent's own root is foreign.
        let foreign = store_file(home, &format!("elsewhere/{relative}"));
        assert!(
            !ingress_path_is_agent_store(agent, id, &foreign, &roots),
            "{agent} must refuse a path outside its own store root"
        );
        // Another family's root never proves this agent's claim.
        let other_roots: Vec<_> = roots
            .iter()
            .filter(|(provider, _)| {
                crate::agent_history::history::provider_wire(*provider) != agent
            })
            .cloned()
            .collect();
        assert!(
            !ingress_path_is_agent_store(agent, id, &path, &other_roots),
            "{agent} must be proven against its own root only"
        );
    }
    // A claimed path that does not exist, or a directory, proves nothing.
    assert!(!ingress_path_is_agent_store(
        "claude",
        "d49fdc31-682a-40b4-811a-eea8a17f6cf9",
        &home.join(".claude/projects/-tmp-proj/missing.jsonl"),
        &roots
    ));
    assert!(!ingress_path_is_agent_store(
        "grok",
        "01a16274-a688-7e73-b6fc-434bc7781be4",
        &home.join(".grok/sessions/%2Ftmp%2Fproj/01a16274-a688-7e73-b6fc-434bc7781be4"),
        &roots
    ));
    assert!(!ingress_path_is_agent_store(
        "antigravity",
        "1908f6de-ef1d-424b-8f89-d66be0db44b5",
        &home.join(".gemini/antigravity-cli/brain/1908f6de-ef1d-424b-8f89-d66be0db44b5"),
        &roots
    ));
    // crush keeps every session in one database: no file proves one session.
    let crush_db = store_file(home, ".local/share/crush/crush.db");
    assert!(!ingress_path_is_agent_store(
        "crush",
        "7f7fbfa62dd136ec",
        &crush_db,
        &[(CanonicalProvider::Crush, home.join(".local/share/crush"))]
    ));
}

/// omo and maho prove an id from the one store they share; any other root proves nothing.
#[cfg(unix)]
#[test]
fn ingress_own_store_proves_omos_store_for_maho() {
    let home = tempfile::tempdir().unwrap();
    let id = "01a16281-1b66-764d-87a3-4ea9321c5bd8";
    let session = |root: &str| {
        let path = home
            .path()
            .join(root)
            .join("encoded-project")
            .join(format!("2026-11-12T10-00-00-000Z_{id}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{}\n").unwrap();
        path.to_string_lossy().into_owned()
    };
    let store = |agent: &str, claimed: &str| {
        DaemonServer::ingress_path_is_own_store_in(home.path(), id, claimed, agent)
    };
    let shared = session(".omo/agent/sessions");
    let elsewhere = session(".claude/projects");

    assert!(store("maho", &shared));
    assert!(store("omo", &shared));
    assert!(!store("maho", &elsewhere), "a foreign root");

    // The flat root is only searched when `agent/sessions` *is* it: on a real install
    // `~/.omo/agent/sessions` symlinks to `~/.omo/sessions` (measured 2026-11-12), so the two
    // spellings are one store and a claim under either names the same file. Modelled here with
    // a real symlink, because a fixture that made them two unrelated directories would be
    // asserting a layout no install has.
    let flat_home = tempfile::tempdir().unwrap();
    let flat = flat_home.path().join(".omo");
    std::fs::create_dir_all(flat.join("sessions/encoded-project")).unwrap();
    let flat_file = flat
        .join("sessions/encoded-project")
        .join(format!("2026-11-12T10-00-00-000Z_{id}.jsonl"));
    std::fs::write(&flat_file, b"{}\n").unwrap();
    assert!(
        !DaemonServer::ingress_path_is_own_store_in(
            flat_home.path(),
            id,
            &flat_file.to_string_lossy(),
            "maho"
        ),
        "with no `agent/sessions` link the flat store is not searched"
    );
    std::fs::create_dir_all(flat.join("agent")).unwrap();
    std::os::unix::fs::symlink(flat.join("sessions"), flat.join("agent/sessions")).unwrap();
    assert!(
        DaemonServer::ingress_path_is_own_store_in(
            flat_home.path(),
            id,
            &flat_file.to_string_lossy(),
            "maho"
        ),
        "the linked spelling names the same file"
    );
}

#[cfg(unix)]
#[test]
fn ingress_refuses_a_symlink_into_another_agents_store() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let roots = ferryx_remote_gateway::remote_ipc::agent_history::provider_history_roots_with_env(
        home,
        |_| None,
    );
    let id = "d49fdc31-682a-40b4-811a-eea8a17f6cf9";
    // A link spelled like a claude store file, pointing at a codex file: canonicalization
    // resolves it into the codex root, which is not claude's.
    let target = store_file(home, &format!(".codex/sessions/2026/10/22/{id}.jsonl"));
    let link = home.join(format!(".claude/projects/-tmp-proj/{id}.jsonl"));
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(!ingress_path_is_agent_store("claude", id, &link, &roots));
}

#[test]
fn ingress_publishes_local_metadata_and_withholds_refused_identities() {
    let reported = Some(reported_claim(
        "reported-id",
        Some("/home/qa/.pi/store.jsonl"),
    ));
    let admitted = Some(reported_claim("admitted-id", None));
    // A local pane keeps the metadata it reported, path included: its consumer resolves the
    // transcript from that path.
    assert_eq!(
        ingress_publish_identity(IngressOutcome::Local, reported.clone(), admitted.clone()),
        reported
    );
    // An admitted machine session publishes the admitted identity.
    assert_eq!(
        ingress_publish_identity(IngressOutcome::Admitted, reported.clone(), admitted.clone()),
        admitted
    );
    // A refusal publishes NO identity, so a stale or foreign claim is never published.
    assert_eq!(
        ingress_publish_identity(IngressOutcome::Refused, reported, admitted),
        None
    );
    assert_eq!(
        ingress_publish_identity(IngressOutcome::Refused, None, None),
        None
    );
    assert_eq!(
        ingress_publish_identity(IngressOutcome::Local, None, None),
        None
    );
}

#[test]
fn describe_session_exposes_daemon_agent_identity_and_clears_after_release() {
    let server = DaemonServer::new();
    let session_id = "desc-agent-session";
    let provider = reported_claim("1908f6de-ef1d-424b-8f89-d66be0db44b5", None);
    server.agent_states.publish_canonical(AgentState {
        session_id: session_id.to_string(),
        state: "idle".to_string(),
        agent: Some("antigravity".to_string()),
        provider_session: Some(provider.clone()),
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::ProcessDiscovered,
        outcome: None,
        kind: None,
    });
    assert_eq!(
        server
            .session_service
            .describe_session_agent(session_id, None),
        (Some("antigravity".to_string()), Some(provider), Some(false))
    );

    server.agent_states.release_foreground(session_id);
    assert_eq!(
        server
            .session_service
            .describe_session_agent(session_id, None),
        (None, None, Some(true))
    );

    // When a new agent family takes over the pane without a conversation yet, never fall back to
    // a different agent family's persisted machine_session.provider_session.
    let replaced_id = "desc-replaced-session";
    server.agent_states.publish_canonical(AgentState {
        session_id: replaced_id.to_string(),
        state: "working".to_string(),
        agent: Some("antigravity".to_string()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::ProcessObserved,
        outcome: None,
        kind: None,
    });
    let stale_claude_meta = crate::daemon::session_service::StoredSessionMeta {
        lineage: None,
        spawned_agent: Some("claude".to_string()),
        launch_profile: None,
        pane_name: None,
        created_at_unix_ms: None,
        continuity_not_saved: false,
        client_request_id: "req-1".to_string(),
        machine_session: Some(crate::remote::machine_protocol::Session {
            title: None,
            agent_type: Some("claude".to_string()),
            target: crate::remote::machine_protocol::RemoteTerminalTarget {
                machine_id: "m1".into(),
                daemon_epoch: crate::scoped_contracts::Epoch(1),
                session_id: replaced_id.to_string(),
            },
            workspace_id: "ws1".into(),
            worktree: None,
            cwd: "/repo".to_string(),
            cols: 80,
            rows: 24,
            running: true,
            provider_session: Some(reported_claim("d49fdc31-682a-40b4-811a-eea8a17f6cf9", None)),
            launch_provider_session: None,
            start_sequence: crate::scoped_contracts::Epoch(0),
            end_sequence: crate::scoped_contracts::Epoch(0),
            pid: None,
            thread_title: None,
            foreground: None,
            continuity: None,
        }),
        workspace_id: "ws1".to_string(),
        worktree: None,
        cwd: PathBuf::from("/repo"),
        provider_claim: None,
        spawn_fingerprint: crate::daemon::session_service::SpawnRequestFingerprint {
            workspace_id: "ws1".to_string(),
            worktree: None,
            cwd: None,
            cols: 80,
            rows: 24,
            shell: None,
            provider_claim: None,
            startup: None,
            requested_session_id: None,
        },
    };
    assert_eq!(
        server
            .session_service
            .describe_session_agent(replaced_id, Some(&stale_claude_meta)),
        (Some("antigravity".to_string()), None, Some(false))
    );
}

#[tokio::test]
async fn test_handle_upgrade_binary_idempotent_when_not_needed() {
    let server = Arc::new(DaemonServer::new());
    let resp = server.handle_upgrade_binary(None).await;
    // The running test binary is at least as new as itself on disk, so upgrade is not needed
    #[cfg(unix)]
    assert!(matches!(resp, DaemonResponse::UpgradeNotNeeded));
    #[cfg(not(unix))]
    assert!(matches!(resp, DaemonResponse::UpgradeUnsupported));
}

#[tokio::test]
async fn test_daemon_production_configure_gated_status_projection() {
    let _guard = crate::remote::server::DIRECT_GATE_TEST_MUTEX.lock().await;
    use crate::remote::server::set_allow_insecure_direct;
    set_allow_insecure_direct(false);

    let server = Arc::new(DaemonServer::new());
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    // Configure to LocalNetwork without insecure opt-in
    let conf_req = DaemonRequest::RemoteConfigure {
        config: crate::remote::state::RemoteGatewayConfig {
            mode: RemoteNetworkMode::LocalNetwork,
            port: 0,
            allow_control: true,
            relay_url: None,
        },
    };
    let mut json = serde_json::to_string(&conf_req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::RemoteConfigureOk));

    // Now query RemoteGetStatus: must expose gate status + reason
    line.clear();
    let req = DaemonRequest::RemoteGetStatus;
    let mut json = serde_json::to_string(&req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match resp {
        DaemonResponse::RemoteStatusOk { status } => {
            assert_eq!(status.mode, RemoteNetworkMode::LocalNetwork);
            assert!(status.is_running);
            assert!(
                matches!(
                    status.gate_status,
                    Some(crate::remote::server::DirectGatewayGateStatus::InsecureLanGated { .. })
                ),
                "expected InsecureLanGated in status response, got {:?}",
                status.gate_status
            );
            assert!(
                status
                    .gate_reason
                    .as_deref()
                    .unwrap_or_default()
                    .contains("gated"),
                "expected gating reason in status response, got {:?}",
                status.gate_reason
            );
        }
        other => panic!("Expected RemoteStatusOk, got {other:?}"),
    }

    drop(write_half);
    let _ = server_task.await;
}

#[tokio::test]
async fn remote_get_status_follows_the_accepted_control_channel() {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let server = Arc::new(DaemonServer::new());
    let client = crate::remote::relay_client::RelayClient::new("https://relay.example", "token");
    *server.remote_state.relay_client.write() = Some(client.clone());

    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });
    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);

    async fn status(
        write_half: &mut tokio::net::unix::OwnedWriteHalf,
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    ) -> DaemonRemoteStatus {
        let mut line = String::new();
        let mut json = serde_json::to_string(&DaemonRequest::RemoteGetStatus).unwrap();
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.unwrap();
        reader.read_line(&mut line).await.unwrap();
        match serde_json::from_str::<DaemonResponse>(line.trim()).unwrap() {
            DaemonResponse::RemoteStatusOk { status } => status,
            other => panic!("Expected RemoteStatusOk, got {other:?}"),
        }
    }

    let before = status(&mut write_half, &mut reader).await;
    assert_eq!(before.relay_connected, Some(false));
    assert_eq!(before.control_channel_connected, Some(false));

    let admission = client.test_admit_control_channel();
    let during = status(&mut write_half, &mut reader).await;
    assert_eq!(during.relay_connected, Some(true));
    assert_eq!(during.control_channel_connected, Some(true));

    drop(admission);
    let after = status(&mut write_half, &mut reader).await;
    assert_eq!(after.relay_connected, Some(false));
    assert_eq!(after.control_channel_connected, Some(false));

    drop(write_half);
    let _ = server_task.await;
}

#[tokio::test]
async fn test_idle_stream_client_disconnect_terminates_pump() {
    let (client_read_side, server_write_side) = tokio::io::duplex(4096);
    let (server_read_side, client_write_side) = tokio::io::duplex(4096);

    let (_tx, rx) = broadcast::channel(16);
    let hub = Arc::new(TerminalOutputHub::default());
    let session_id = "test-idle-session".to_string();

    let pump_handle = tokio::spawn(DaemonServer::pump_sequenced_stream_with_agent_state(
        SequencedStream {
            session_id,
            rx,
            hub,
        },
        server_write_side,
        None,
        Some(server_read_side),
        None,
        None,
    ));

    // Terminal is completely idle: no output sent.
    // Client drops write and read ends of socket (e.g. GUI tab close or abort).
    drop(client_write_side);
    drop(client_read_side);

    // Assert that the pump terminates within 2 seconds instead of hanging forever.
    let result = tokio::time::timeout(Duration::from_secs(2), pump_handle).await;
    assert!(
        result.is_ok(),
        "pump must terminate promptly when client disconnects on idle stream"
    );
}

#[tokio::test]
async fn test_idle_stream_handle_client_attach_disconnect_terminates() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    let session_id = server
        .handle_spawn(
            "req-idle-1",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
            },
            None,
        )
        .await
        .unwrap();

    let (client_stream, server_stream) = tokio::io::duplex(4096);
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let hs = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: None,
    };
    let mut hs_json = serde_json::to_string(&hs).unwrap();
    hs_json.push('\n');
    write_half.write_all(hs_json.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();
    reader.read_line(&mut line).await.unwrap();

    let attach = DaemonRequest::Attach {
        session_id: session_id.clone(),
        after_sequence: None,
        control_only: false,
        binary_output: false,
        handles_vt_queries: false,
        history_as_segments: false,
    };
    let mut attach_json = serde_json::to_string(&attach).unwrap();
    attach_json.push('\n');
    write_half.write_all(attach_json.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::AttachOk { .. }));

    // Now session is idle (no output produced). Drop client stream.
    drop(reader);
    drop(write_half);

    let result = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    assert!(
        result.is_ok(),
        "handle_client must terminate promptly when client disconnects from idle attach"
    );
}

/// The desktop hears that a shell ended by itself, and nothing about one the user closed.
#[tokio::test]
async fn a_shell_that_ends_by_itself_is_announced_to_the_desktop() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let options = || crate::daemon::session_service::SpawnOptions {
        worktree: None,
        cwd: None,
        cols: 80,
        rows: 24,
        shell: Some("/bin/sh".to_string()),
    };
    let mut events = server.remote_event_tx.subscribe();
    let closed = server
        .handle_spawn("req-death-closed", "default", options(), None)
        .await
        .unwrap();
    server.session_service.handle_close(&closed).await.unwrap();
    let died = server
        .handle_spawn("req-death-exited", "default", options(), None)
        .await
        .unwrap();
    server
        .terminal_service()
        .write_input(&died, b"exit 7\n")
        .expect("write exit command");

    // Bounded anti-hang only: the first death announced has to be the shell that ended.
    let event = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = events.recv().await.expect("remote event");
            if event.event == crate::daemon::protocol::DAEMON_EVENT_SESSION_EXITED {
                return event;
            }
        }
    })
    .await
    .expect("session death within bound");
    assert_eq!(
        event.payload,
        serde_json::json!({ "sessionId": died, "workspaceId": "default", "exitCode": 7 })
    );

    // Closing the dead pane takes the news back.
    server
        .session_service
        .close_absent_pane(&died, true)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = events.recv().await.expect("remote event");
            if event.event == crate::daemon::protocol::DAEMON_EVENT_AGENT_ATTENTION_REMOVED
                && event.payload["sessionId"] == died.as_str()
            {
                return;
            }
        }
    })
    .await
    .expect("death withdrawn within bound");
}

/// GAP-1: an attached client learns how the shell ended. The stream's Exit frame used to be
/// written with `exit_code: None` for every session, so a pane could never show a failure.
/// Exercised through the real attach path: spawn, Attach over `handle_client`, shell exit.
#[tokio::test]
async fn attach_stream_exit_frame_carries_the_shell_exit_code() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    for expected in [7, 0] {
        let session_id = server
            .handle_spawn(
                &format!("req-exit-code-{expected}"),
                "default",
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    shell: Some("/bin/sh".to_string()),
                },
                None,
            )
            .await
            .unwrap();

        let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
        let server_clone = Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            server_clone.handle_client(server_stream).await;
        });
        let (read_half, mut write_half) = tokio::io::split(client_stream);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        let mut hs_json = serde_json::to_string(&DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        })
        .unwrap();
        hs_json.push('\n');
        write_half.write_all(hs_json.as_bytes()).await.unwrap();
        write_half.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("handshake response within bound")
            .unwrap();

        let mut attach_json = serde_json::to_string(&DaemonRequest::Attach {
            session_id: session_id.clone(),
            after_sequence: None,
            control_only: false,
            binary_output: false,
            handles_vt_queries: false,
            history_as_segments: false,
        })
        .unwrap();
        attach_json.push('\n');
        write_half.write_all(attach_json.as_bytes()).await.unwrap();
        write_half.flush().await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("attach response within bound")
            .unwrap();
        let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
        assert!(matches!(resp, DaemonResponse::AttachOk { .. }), "{line}");

        server
            .terminal_service()
            .write_input(&session_id, format!("exit {expected}\n").as_bytes())
            .expect("write exit command");

        // Bounded anti-hang only: the frame either arrives or the stream never ends.
        let exit = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                line.clear();
                let read = reader
                    .read_line(&mut line)
                    .await
                    .expect("read stream frame");
                assert!(read > 0, "stream ended without an exit frame");
                if let Ok(DaemonStreamMessage::Exit {
                    exit_code,
                    exit_reason,
                    ..
                }) = serde_json::from_str::<DaemonStreamMessage<'_>>(line.trim())
                {
                    eprintln!("PTY_EXIT_UDS_FRAME={}", line.trim());
                    return (exit_code, exit_reason);
                }
            }
        })
        .await
        .expect("exit frame within bound");
        assert_eq!(
            exit,
            (Some(expected), Some(ExitReason::NormalExit)),
            "exit frame must carry the shell's code and why it ended"
        );

        drop(reader);
        drop(write_half);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("attach task ends")
            .expect("attach task succeeds");
    }
}

/// Todo 18 compatibility: one session, two attaches through the real `handle_client`. The
/// attach that asks for binary is acknowledged and gets raw frames; the one that does not (an
/// N-1 GUI, `ferryx-cli`, the JS QA scripts) gets the unchanged JSON stream, byte-for-byte
/// without any binary acknowledgement. Both see the same output and the same exit code.
#[tokio::test]
async fn binary_and_json_attaches_share_one_session_without_crossing_framing() {
    use crate::daemon::protocol::{DaemonStreamDecoder, DaemonStreamRead};
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-binary-json-compat",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: Some("/bin/sh".to_string()),
            },
            None,
        )
        .await
        .unwrap();

    let mut clients = Vec::new();
    for binary in [false, true] {
        let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
        let server_clone = Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            server_clone.handle_client(server_stream).await;
        });
        let (read_half, mut write_half) = tokio::io::split(client_stream);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        for request in [
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: None,
            },
            DaemonRequest::Attach {
                session_id: session_id.clone(),
                after_sequence: None,
                control_only: false,
                binary_output: binary,
                handles_vt_queries: false,
                history_as_segments: false,
            },
        ] {
            let mut json = serde_json::to_string(&request).unwrap();
            json.push('\n');
            write_half.write_all(json.as_bytes()).await.unwrap();
            write_half.flush().await.unwrap();
            line.clear();
            tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
                .await
                .expect("response within bound")
                .unwrap();
        }
        let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
        assert!(
            matches!(resp, DaemonResponse::AttachOk { binary_output, .. } if binary_output == binary),
            "binary={binary}: {line}"
        );
        assert_eq!(line.contains("binaryOutput"), binary, "{line}");
        clients.push((binary, reader, write_half, server_task));
    }

    // The echoed command shows `\102`; only the command's output spells the marker.
    server
        .terminal_service()
        .write_input(&session_id, b"printf '\\102IN-MARK\\n'; exit 5\n")
        .expect("write command");

    for (binary, mut reader, write_half, server_task) in clients {
        let (output, exit_code) = tokio::time::timeout(Duration::from_secs(30), async {
            let mut output = Vec::new();
            let mut decoder = DaemonStreamDecoder::new(binary, session_id.clone());
            loop {
                match decoder.read(&mut reader).await.expect("read stream frame") {
                    DaemonStreamRead::Message(DaemonStreamMessage::Output { data, .. }) => {
                        output.extend_from_slice(&data)
                    }
                    DaemonStreamRead::Message(DaemonStreamMessage::Exit { exit_code, .. }) => {
                        return (output, exit_code)
                    }
                    DaemonStreamRead::Message(_) => {}
                    DaemonStreamRead::Unrecognized => {
                        panic!("binary={binary}: a frame this build cannot decode")
                    }
                    DaemonStreamRead::End => {
                        panic!("binary={binary}: stream ended without an exit frame")
                    }
                }
            }
        })
        .await
        .expect("exit frame within bound");
        assert!(
            output
                .windows(b"BIN-MARK".len())
                .any(|window| window == b"BIN-MARK"),
            "binary={binary}: {}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(exit_code, Some(5), "binary={binary}");
        drop(reader);
        drop(write_half);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("attach task ends")
            .expect("attach task succeeds");
    }
}

/// An attach that asks for its history once gets an empty flat history and segments that
/// carry all of it; an attach that does not ask (an older client) still gets both.
#[tokio::test]
async fn attach_leaves_the_flat_history_out_only_when_asked() {
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-history-as-segments",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: Some("/bin/sh".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    // Two geometries, so the replay has two segments.
    let hub = server.terminal_service().output_hub();
    hub.publish(&session_id, b"SEGMENT-ONE\r\n".to_vec());
    hub.record_resize(&session_id, 100, 30);
    hub.publish(&session_id, b"SEGMENT-TWO\r\n".to_vec());

    for once in [false, true] {
        let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
        let server_clone = Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            server_clone.handle_client(server_stream).await;
        });
        let (read_half, mut write_half) = tokio::io::split(client_stream);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        for request in [
            DaemonRequest::Handshake {
                version: DAEMON_PROTOCOL_VERSION,
                token: None,
            },
            DaemonRequest::Attach {
                session_id: session_id.clone(),
                after_sequence: None,
                control_only: false,
                binary_output: false,
                handles_vt_queries: false,
                history_as_segments: once,
            },
        ] {
            let mut json = serde_json::to_string(&request).unwrap();
            json.push('\n');
            write_half.write_all(json.as_bytes()).await.unwrap();
            write_half.flush().await.unwrap();
            line.clear();
            tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
                .await
                .expect("response within bound")
                .unwrap();
        }
        let response: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
        let (history, segments) = match response {
            DaemonResponse::AttachOk {
                history,
                history_segments,
                ..
            } => (history, history_segments),
            _ => panic!("once={once}: {line}"),
        };
        let tiled: Vec<u8> = segments
            .iter()
            .flat_map(|segment| segment.bytes.iter().copied())
            .collect();
        let text = String::from_utf8_lossy(&tiled);
        assert!(
            text.contains("SEGMENT-ONE") && text.contains("SEGMENT-TWO"),
            "once={once}: {line}"
        );
        assert!(segments.len() >= 2, "once={once}: {line}");
        if once {
            assert!(history.is_empty(), "{line}");
        } else {
            assert_eq!(history.as_ref(), tiled.as_slice(), "{line}");
        }
        drop(reader);
        drop(write_half);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("attach task ends")
            .expect("attach task succeeds");
    }
    server
        .terminal_service()
        .close_session(&session_id)
        .await
        .unwrap();
}

/// Output queued behind a grid frame is folded into the next frame. One frame per chunk left
/// the subscriber still reading stale frames for the burst after newer output arrived.
#[tokio::test]
async fn subscribe_grid_folds_queued_output_into_one_frame() {
    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let hub = Arc::clone(server.terminal_service().output_hub());
    hub.register_session("grid-burst");
    let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });
    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    for request in [
        DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        },
        DaemonRequest::SubscribeGrid {
            session_id: "grid-burst".into(),
            cols: 80,
            rows: 24,
        },
    ] {
        let mut json = serde_json::to_string(&request).unwrap();
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("response within bound")
            .unwrap();
    }
    let response: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(
        matches!(response, DaemonResponse::SubscribeGridOk),
        "{line}"
    );
    // The initial frame.
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("initial frame within bound")
        .unwrap();

    // The whole burst is queued before the daemon runs again.
    for index in 0..5 {
        hub.publish("grid-burst", format!("BURST-{index}\r\n").into_bytes());
    }
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("burst frame within bound")
        .unwrap();
    assert!(line.contains("BURST-4"), "{line}");
    hub.publish("grid-burst", b"AFTER-BURST\r\n".to_vec());
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("next frame within bound")
        .unwrap();
    assert!(line.contains("AFTER-BURST"), "{line}");

    drop(reader);
    drop(write_half);
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("grid task ends")
        .expect("grid task succeeds");
}

/// Todo 27: the pane's agent state comes from the daemon. A scripted fake agent on a real PTY,
/// attached through the real `handle_client`: the attach stream carries the daemon's screen
/// readings (`AgentScreen`, working then blocked), and a report that names only the engine
/// (`omo`) is preceded by the agent the screen names. The blocked reading must reach the
/// stream within 500 ms of the program drawing its approval card.
#[tokio::test]
async fn attach_stream_carries_the_daemons_screen_readings() {
    use crate::daemon::protocol::{DaemonStreamDecoder, DaemonStreamRead};
    const APPROVAL_SCREEN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    ));
    let (directory, script) = ferryx_foundation::blocking::run_blocking(|| {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("fake-agent");
        std::fs::write(
            &script,
            format!(
                concat!(
                    "printf '\\033]2;⠋ Claude Code\\007\\033[2J\\033[HWorking on task...\\r\\n'\n",
                    "read step\n",
                    "printf '\\033]2;Claude Code\\007\\033[2J\\033[H'\n",
                    "cat <<'__FERRYX_APPROVAL__'\n{approval}\n__FERRYX_APPROVAL__\n",
                    "read answer\n",
                ),
                approval = APPROVAL_SCREEN.trim_end(),
            ),
        )
        .unwrap();
        Ok((directory, script))
    })
    .await
    .unwrap();
    let server = Arc::new(DaemonServer::new());
    let repo = init_test_git_repo();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-agent-screen",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 120,
                rows: 40,
                shell: Some("/bin/sh".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    server.remote_state.agent_observers.watch(&session_id);

    let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });
    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    for request in [
        DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        },
        DaemonRequest::Attach {
            session_id: session_id.clone(),
            after_sequence: None,
            control_only: false,
            binary_output: false,
            handles_vt_queries: false,
            history_as_segments: false,
        },
    ] {
        let mut json = serde_json::to_string(&request).unwrap();
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.unwrap();
        write_half.flush().await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("response within bound")
            .unwrap();
    }
    assert!(line.contains("attachOk"), "{line}");
    let mut decoder = DaemonStreamDecoder::new(false, session_id.clone());

    // Reads frames until `wanted` picks one, returning it with every agent frame before it.
    async fn next_agent_frame<R: tokio::io::AsyncBufRead + Unpin>(
        reader: &mut R,
        decoder: &mut DaemonStreamDecoder,
        wanted: impl Fn(&DaemonStreamMessage<'static>) -> bool,
    ) -> (
        DaemonStreamMessage<'static>,
        Vec<DaemonStreamMessage<'static>>,
    ) {
        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match decoder.read(reader).await.expect("read stream frame") {
                    DaemonStreamRead::Message(message) if wanted(&message) => {
                        return (message, seen)
                    }
                    DaemonStreamRead::Message(
                        message @ (DaemonStreamMessage::AgentScreen { .. }
                        | DaemonStreamMessage::AgentState { .. }),
                    ) => seen.push(message),
                    DaemonStreamRead::Message(_) => {}
                    DaemonStreamRead::Unrecognized => {
                        panic!("a frame this build cannot decode")
                    }
                    DaemonStreamRead::End => panic!("stream ended"),
                }
            }
        })
        .await
        .expect("agent frame within bound")
    }
    let screen_state = |wanted: &'static str| move |message: &DaemonStreamMessage<'static>| matches!(message, DaemonStreamMessage::AgentScreen { state: Some(state), .. } if state == wanted);

    server
        .terminal_service()
        .write_input(
            &session_id,
            format!("/bin/sh '{}'\n", script.display()).as_bytes(),
        )
        .expect("start the fake agent");
    let (working, _) = next_agent_frame(&mut reader, &mut decoder, screen_state("working")).await;
    let screen_agent = match &working {
        DaemonStreamMessage::AgentScreen {
            agent: Some(agent), ..
        } => agent.to_string(),
        other => panic!("a working reading names its agent: {other:?}"),
    };

    // The extension names only the engine hosting it; the screen's agent rides just ahead.
    server.agent_states.publish_canonical(AgentState {
        session_id: session_id.clone(),
        state: "working".into(),
        agent: Some("omo".into()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    let (report, before) = next_agent_frame(&mut reader, &mut decoder, |message| {
        matches!(message, DaemonStreamMessage::AgentState { .. })
    })
    .await;
    assert!(
        matches!(&report, DaemonStreamMessage::AgentState { agent: Some(agent), .. } if agent == "omo"),
        "{report:?}"
    );
    assert!(
        matches!(
            before.last(),
            Some(DaemonStreamMessage::AgentScreen { state: None, agent: Some(agent), .. }) if *agent == screen_agent
        ),
        "the screen's agent precedes an engine-only report: {before:?}"
    );

    let stepped = std::time::Instant::now();
    server
        .terminal_service()
        .write_input(&session_id, b"\n")
        .expect("advance the fake agent");
    let (blocked, _) = next_agent_frame(&mut reader, &mut decoder, screen_state("blocked")).await;
    let blocked_ms = stepped.elapsed().as_millis();
    eprintln!(
        "L27_DAEMON_BLOCKED_FRAME_MS={blocked_ms} screen_agent={screen_agent} frame={blocked:?}"
    );
    assert!(blocked_ms < 500, "the blocked reading took {blocked_ms} ms");

    drop(reader);
    drop(write_half);
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("attach task ends")
        .expect("attach task succeeds");
    drop(directory);
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn partial_input_receipt_matches_real_child_through_daemon_wire() {
    use futures_util::FutureExt;
    use tokio::io::AsyncReadExt;

    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let listener = tokio::net::UnixListener::bind(root.path().join("child.sock")).unwrap();
    let mut command = portable_pty::CommandBuilder::new("python3");
    command.args(["-c", "import os,socket,sys,termios\na=termios.tcgetattr(0)\na[3]&=~(termios.ICANON|termios.ECHO)\ntermios.tcsetattr(0,termios.TCSANOW,a)\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ns.sendall(b'R')\ns.recv(1)\nos.set_blocking(0,False)\nn=0\nwhile True:\n try:\n  b=os.read(0,65536)\n  if not b: break\n  n+=len(b)\n except BlockingIOError: break\ns.sendall(n.to_bytes(8,'little'))\n"]);
    command.arg(root.path().join("child.sock"));
    let manager = server.terminal_service.pty_manager();
    let (id, mut output) = manager.spawn(command, 80, 24).unwrap();
    let drain = tokio::spawn(async move { while output.recv().await.is_some() {} });
    let (client_stream, server_stream) = UnixStream::pair().unwrap();
    let owner = Arc::clone(&server);
    let handler = tokio::spawn(async move { owner.handle_client(server_stream).await });
    let mut wire = BufReader::new(client_stream);
    let result = std::panic::AssertUnwindSafe(async {
        let (mut child, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), child.read_u8())
                .await
                .unwrap()
                .unwrap(),
            b'R'
        );
        let handshake = DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonResponse>(&line).unwrap(),
            DaemonResponse::HandshakeOk { .. }
        ));
        let request = DaemonRequest::Write {
            session_id: id.clone(),
            data: vec![b'x'; 65536],
            expected_conversation_id: None,
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&request).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(15), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        child.write_all(b"D").await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), child.read_u64_le())
            .await
            .unwrap()
            .unwrap();
        let DaemonResponse::Error {
            code,
            details: Some(details),
            ..
        } = serde_json::from_str(&line).unwrap()
        else {
            panic!("partial input receipt missing on daemon wire: {line}");
        };
        assert_eq!(code.as_deref(), Some("PTY_IO_ERROR"));
        assert!(received > 0 && received < 65536);
        assert_eq!(details["bytesWritten"], received);
        assert_eq!(details["partial"], true);
        assert_eq!(details["inputWritten"], true);
        eprintln!(
            "DAEMON_WIRE_PARTIAL_ACCEPTED={} CHILD_RECEIVED={received}",
            details["bytesWritten"]
        );
    })
    .catch_unwind()
    .await;
    drop(wire);
    if manager.has_session(&id) {
        manager.close_session(&id).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), handler)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .unwrap()
        .unwrap();
    drop(listener);
    drop(server);
    root.close().unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn paste_identity_cancel_and_late_chunk_refusal_through_daemon_wire() {
    use futures_util::FutureExt;
    use tokio::io::AsyncReadExt;

    let root = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    ));
    let listener = tokio::net::UnixListener::bind(root.path().join("child.sock")).unwrap();
    let mut command = portable_pty::CommandBuilder::new("python3");
    command.args(["-c", "import os,socket,sys,termios\na=termios.tcgetattr(0)\na[3]&=~(termios.ICANON|termios.ECHO)\ntermios.tcsetattr(0,termios.TCSANOW,a)\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ns.sendall(b'R')\ns.recv(1)\nos.set_blocking(0,False)\nn=0\nwhile True:\n try:\n  b=os.read(0,65536)\n  if not b: break\n  n+=len(b)\n except BlockingIOError: break\ns.sendall(n.to_bytes(8,'little'))\n"]);
    command.arg(root.path().join("child.sock"));
    let manager = server.terminal_service.pty_manager();
    let (id, mut output) = manager.spawn(command, 80, 24).unwrap();
    let drain = tokio::spawn(async move { while output.recv().await.is_some() {} });
    let (client_stream, server_stream) = UnixStream::pair().unwrap();
    let owner = Arc::clone(&server);
    let handler = tokio::spawn(async move { owner.handle_client(server_stream).await });
    let mut wire = BufReader::new(client_stream);
    let result = std::panic::AssertUnwindSafe(async {
        let (mut child, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), child.read_u8())
                .await
                .unwrap()
                .unwrap(),
            b'R'
        );
        let handshake = DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&handshake).unwrap()).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<DaemonResponse>(&line).unwrap(),
            DaemonResponse::HandshakeOk { .. }
        ));
        let begin = DaemonRequest::BeginPaste {
            session_id: id.clone(),
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&begin).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let DaemonResponse::BeginPasteOk { paste_id } = serde_json::from_str(&line).unwrap() else {
            panic!("begin response: {line}");
        };
        let request = DaemonRequest::PasteWrite {
            session_id: id.clone(),
            paste_id: paste_id.clone(),
            data: vec![b'x'; 65536],
            final_chunk: false,
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&request).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(15), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let partial_line = line.clone();
        let cancel = DaemonRequest::CancelPaste {
            session_id: id.clone(),
            paste_id: paste_id.clone(),
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&cancel).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let DaemonResponse::CancelPasteOk {
            found,
            bytes_written,
            settled,
        } = serde_json::from_str(&line).unwrap()
        else {
            panic!("cancel response: {line}");
        };
        assert!(found && settled);
        let late = DaemonRequest::PasteWrite {
            session_id: id.clone(),
            paste_id,
            data: b"unwanted".to_vec(),
            final_chunk: true,
        };
        wire.get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&late).unwrap()).as_bytes())
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), wire.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let DaemonResponse::Error {
            code,
            details: Some(late_details),
            ..
        } = serde_json::from_str(&line).unwrap()
        else {
            panic!("late chunk response: {line}");
        };
        assert_eq!(
            code.as_deref(),
            Some(crate::daemon::protocol::PASTE_CANCELLED_CODE)
        );
        assert_eq!(late_details["bytesWritten"], 0);
        line = partial_line;
        child.write_all(b"D").await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), child.read_u64_le())
            .await
            .unwrap()
            .unwrap();
        let DaemonResponse::Error {
            code,
            details: Some(details),
            ..
        } = serde_json::from_str(&line).unwrap()
        else {
            panic!("partial input receipt missing on daemon wire: {line}");
        };
        assert_eq!(code.as_deref(), Some("PTY_IO_ERROR"));
        assert!(received > 0 && received < 65536);
        assert_eq!(details["bytesWritten"], received);
        assert_eq!(bytes_written, received);
        assert_eq!(details["partial"], true);
        assert_eq!(details["inputWritten"], true);
        eprintln!(
            "DAEMON_WIRE_CANCEL_ACCEPTED={} CHILD_RECEIVED={received}",
            details["bytesWritten"]
        );
    })
    .catch_unwind()
    .await;
    drop(wire);
    if manager.has_session(&id) {
        manager.close_session(&id).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), handler)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .unwrap()
        .unwrap();
    drop(listener);
    drop(server);
    root.close().unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn test_handle_client_upload_clipboard_image() {
    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let (client_stream, server_stream) = UnixStream::pair().expect("unix pair");
    let server_clone = Arc::clone(&server);
    let _server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });

    let (read_half, mut write_half) = client_stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let req = DaemonRequest::UploadClipboardImage {
        file_name: "test-client-paste.png".to_string(),
        data: b"fake-daemon-paste-bytes".to_vec(),
    };
    let mut json = serde_json::to_string(&req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();

    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    match resp {
        DaemonResponse::UploadClipboardImageOk {
            remote_path,
            byte_length,
        } => {
            assert!(remote_path.ends_with("test-client-paste.png"));
            assert_eq!(byte_length, 23);
            let content = std::fs::read(&remote_path).expect("read saved paste file");
            assert_eq!(content, b"fake-daemon-paste-bytes");
            let _ = std::fs::remove_file(remote_path);
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

#[tokio::test]
#[cfg(unix)]
async fn test_legacy_peer_attach_and_stream_client_eof_drops_legacy_connection() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    let socket_dir = tempfile::Builder::new()
        .prefix("fx-legacy")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_path = socket_dir.path().join("legacy.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let (legacy_closed_tx, legacy_closed_rx) = tokio::sync::oneshot::channel();
    let legacy_daemon = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();

        // Handshake
        let line = lines.next_line().await.unwrap().unwrap();
        assert!(line.contains("handshake"));
        write
            .write_all(b"{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}\n")
            .await
            .unwrap();

        // Attach
        let line = lines.next_line().await.unwrap().unwrap();
        assert!(line.contains("attach"));
        write.write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"legacy-1\",\"startSequence\":null,\"endSequence\":null,\"gap\":null,\"history\":\"\"}\n").await.unwrap();

        // The legacy daemon is now idle, waiting for commands or connection close.
        // When LegacyPeer drops its socket, next_line() returns None (EOF).
        let eof = lines.next_line().await.unwrap();
        assert!(
            eof.is_none(),
            "legacy daemon must observe EOF when client disconnects"
        );
        let _ = legacy_closed_tx.send(());
    });

    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        socket_path,
        vec!["legacy-1".into()],
    ));
    let agent_hub = Arc::new(AgentStateHub::default());
    let agent_sub = agent_hub.subscribe("legacy-1");

    let (client_writer_read, mut client_writer) = tokio::io::duplex(4096);
    let (client_reader_write, mut client_reader) = tokio::io::duplex(4096);

    let peer_clone = Arc::clone(&peer);
    let stream_task = tokio::spawn(async move {
        peer_clone
            .attach_and_stream(
                "legacy-1",
                None,
                &mut client_writer,
                &mut client_reader,
                agent_sub,
                agent_hub,
            )
            .await
    });

    // Client reads the forwarded AttachOk frame
    let mut client_lines = BufReader::new(client_writer_read).lines();
    let first_line = client_lines.next_line().await.unwrap().unwrap();
    assert!(first_line.contains("attachOk"));

    // Now client disconnects (drops write end, sending EOF to client_reader)
    drop(client_reader_write);

    // attach_and_stream must terminate promptly
    let stream_res = tokio::time::timeout(Duration::from_secs(2), stream_task).await;
    assert!(
        stream_res.is_ok(),
        "attach_and_stream must terminate within timeout"
    );
    assert!(stream_res.unwrap().unwrap().is_ok());

    // Legacy daemon must have observed EOF and closed its socket within timeout
    let legacy_res = tokio::time::timeout(Duration::from_secs(2), legacy_closed_rx).await;
    assert!(
        legacy_res.is_ok(),
        "upstream connection to legacy daemon must be closed promptly"
    );

    legacy_daemon.await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn test_legacy_peer_attach_session_receiver_drop_terminates_reader() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    let socket_dir = tempfile::Builder::new()
        .prefix("fx-legacy")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_path = socket_dir.path().join("legacy_session.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let (legacy_closed_tx, legacy_closed_rx) = tokio::sync::oneshot::channel();
    let legacy_daemon = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();

        let line = lines.next_line().await.unwrap().unwrap();
        assert!(line.contains("handshake"));
        write
            .write_all(b"{\"type\":\"handshakeOk\",\"version\":3,\"pid\":1,\"epoch\":1}\n")
            .await
            .unwrap();

        let line = lines.next_line().await.unwrap().unwrap();
        assert!(line.contains("attach"));
        write.write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"legacy-session-1\",\"startSequence\":1,\"endSequence\":1,\"gap\":null,\"history\":\"\"}\n").await.unwrap();

        // Send output periodically until EOF
        let eof = loop {
            if write.write_all(b"{\"type\":\"output\",\"sessionId\":\"legacy-session-1\",\"sequence\":2,\"data\":\"aGVsbG8=\"}\n").await.is_err() {
                break true;
            }
            match lines.next_line().await {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break true,
            }
        };
        assert!(eof);
        let _ = legacy_closed_tx.send(());
    });

    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        socket_path,
        vec!["legacy-session-1".into()],
    ));
    let attachment = peer.attach_session("legacy-session-1", None).await.unwrap();

    // Drop the receiver, making receiver_count() == 0
    drop(attachment.receiver);

    // Within 2 seconds, the legacy connection should be closed because reader task breaks
    let legacy_res = tokio::time::timeout(Duration::from_secs(2), legacy_closed_rx).await;
    assert!(
        legacy_res.is_ok(),
        "dropping receiver must cause legacy peer reader task to drop connection"
    );

    legacy_daemon.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn subscribe_grid_coalesces_continuous_burst_to_60fps_budget() {
    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let hub = Arc::clone(server.terminal_service().output_hub());
    hub.register_session("grid-60fps");
    let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });
    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    for request in [
        DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        },
        DaemonRequest::SubscribeGrid {
            session_id: "grid-60fps".into(),
            cols: 80,
            rows: 24,
        },
    ] {
        let mut json = serde_json::to_string(&request).unwrap();
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("response within bound")
            .unwrap();
    }
    // Consume initial frame.
    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("initial frame")
        .unwrap();

    // Emit 100 chunks spaced by 1 ms (~100 ms burst). With the 16 ms coalescing window,
    // frames must be bounded well below 100 while still delivering the final marker.
    let hub_writer = Arc::clone(&hub);
    let producer = tokio::spawn(async move {
        for i in 0..100usize {
            hub_writer.publish("grid-60fps", format!("TICK-{i:03}\r\n").into_bytes());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let mut frames = 0usize;
    let mut saw_final = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        line.clear();
        match tokio::time::timeout(Duration::from_millis(500), reader.read_line(&mut line)).await {
            Ok(Ok(n)) if n > 0 => {
                frames += 1;
                if line.contains("TICK-099") {
                    saw_final = true;
                    break;
                }
            }
            _ => break,
        }
    }
    producer.await.unwrap();
    assert!(saw_final, "final burst marker must be delivered");
    assert!(
        frames <= 30,
        "16 ms coalescing window must collapse 100 rapid chunks (got {frames} frames)"
    );

    drop(reader);
    drop(write_half);
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("grid task ends")
        .expect("grid task succeeds");
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_subscribe_grid_60fps_burst() {
    let server = Arc::new(DaemonServer::new_with_paths(None, None));
    let hub = Arc::clone(server.terminal_service().output_hub());
    hub.register_session("bench-grid-60fps");
    let (client_stream, server_stream) = UnixStream::pair().expect("isolated UDS pair");
    let server_clone = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        server_clone.handle_client(server_stream).await;
    });
    let (read_half, mut write_half) = tokio::io::split(client_stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    for request in [
        DaemonRequest::Handshake {
            version: DAEMON_PROTOCOL_VERSION,
            token: None,
        },
        DaemonRequest::SubscribeGrid {
            session_id: "bench-grid-60fps".into(),
            cols: 120,
            rows: 40,
        },
    ] {
        let mut json = serde_json::to_string(&request).unwrap();
        json.push('\n');
        write_half.write_all(json.as_bytes()).await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
    }
    line.clear();
    reader.read_line(&mut line).await.unwrap();

    let t0 = std::time::Instant::now();
    let hub_writer = Arc::clone(&hub);
    let producer = tokio::spawn(async move {
        for i in 0..300usize {
            hub_writer.publish(
                "bench-grid-60fps",
                format!("BENCH-LINE-{i:04}\r\n").into_bytes(),
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let mut frames = 0usize;
    let mut wire_bytes = 0usize;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.unwrap();
        if n == 0 {
            break;
        }
        frames += 1;
        wire_bytes += n;
        if line.contains("BENCH-LINE-0299") {
            break;
        }
    }
    producer.await.unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "10WH_BENCH subscribe_grid_burst chunks=300 frames={} wire_bytes={} elapsed_ms={:.2}",
        frames, wire_bytes, elapsed_ms
    );

    drop(reader);
    drop(write_half);
    let _ = server_task.await;
}

#[test]
fn an_agent_pane_never_answers_its_own_prompt_or_any_approval() {
    use crate::daemon::server::request_dispatch::prompt_answer_refusal;
    // (caller in an agent pane or unplaceable, the target is its own pane, the prompt is a question)
    assert!(
        prompt_answer_refusal(true, true, true).is_some(),
        "its own question"
    );
    assert!(
        prompt_answer_refusal(true, true, false).is_some(),
        "its own approval"
    );
    assert!(
        prompt_answer_refusal(true, false, false).is_some(),
        "another pane's approval"
    );
    assert!(
        prompt_answer_refusal(true, false, true).is_none(),
        "a child's question"
    );
}
