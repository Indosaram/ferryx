use ferryx_daemon::daemon::protocol::{DaemonRequest, DaemonResponse, DAEMON_PROTOCOL_VERSION};
use ferryx_daemon::daemon::proxy::{LegacyPeer, HANDOVER_DESCRIBE_CONCURRENCY};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn handshake_reply() -> String {
    let mut s = serde_json::to_string(&DaemonResponse::HandshakeOk {
        version: DAEMON_PROTOCOL_VERSION,
        pid: std::process::id(),
        epoch: 7,
        binary_path: None,
        binary_mtime_ms: None,
        daemon_version: None,
        capabilities: Vec::new(),
        admission_time_unix_ms: None,
    })
    .unwrap();
    s.push('\n');
    s
}

fn describe_reply(session_id: &str) -> String {
    let v = json!({
        "type": "describeSessionOk",
        "session": {
            "sessionId": session_id,
            "workspaceId": "ws-handover",
            "worktree": null,
            "cwd": "/tmp",
            "cols": 80,
            "rows": 24,
            "running": true,
            "startSequence": null,
            "endSequence": null
        },
        "daemonEpoch": "7"
    });
    format!("{v}\n")
}

#[tokio::test]
async fn legacy_peer_pool_reuses_connections_and_fans_out_handover_describe() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("legacy-pool.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let handshakes = Arc::new(AtomicUsize::new(0));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let hs_srv = Arc::clone(&handshakes);
    let in_flight_srv = Arc::clone(&in_flight);
    let peak_srv = Arc::clone(&peak_in_flight);

    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hs_srv = Arc::clone(&hs_srv);
            let in_flight_srv = Arc::clone(&in_flight_srv);
            let peak_srv = Arc::clone(&peak_srv);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    let reply = match req {
                        DaemonRequest::Handshake { .. } => {
                            hs_srv.fetch_add(1, Ordering::SeqCst);
                            handshake_reply()
                        }
                        DaemonRequest::DescribeSession { session_id } => {
                            let cur = in_flight_srv.fetch_add(1, Ordering::SeqCst) + 1;
                            peak_srv.fetch_max(cur, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            in_flight_srv.fetch_sub(1, Ordering::SeqCst);
                            describe_reply(&session_id)
                        }
                        other => panic!("unexpected request: {other:?}"),
                    };
                    if writer.write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let listed: Vec<String> = (0..24).map(|i| format!("sess-{i:02}")).collect();
    let peer = LegacyPeer::new(socket, listed.clone());

    let owners = peer.describe_sessions_for_handover(&listed).await.unwrap();
    assert_eq!(owners.len(), 24);
    for id in &listed {
        assert_eq!(owners[id].session_id, *id);
    }
    let hs_first = handshakes.load(Ordering::SeqCst);
    assert!(
        hs_first <= HANDOVER_DESCRIBE_CONCURRENCY,
        "expected <= {HANDOVER_DESCRIBE_CONCURRENCY} handshakes for 24 describes, got {hs_first}"
    );
    assert!(
        peak_in_flight.load(Ordering::SeqCst) > 1,
        "expected concurrent DescribeSession fan-out"
    );
    assert!(peer.pool_idle_len() > 0);

    // Second round reuses warm pooled connections with zero new handshakes.
    let owners2 = peer.describe_sessions_for_handover(&listed).await.unwrap();
    assert_eq!(owners2.len(), 24);
    assert_eq!(handshakes.load(Ordering::SeqCst), hs_first);

    server.abort();
}

#[tokio::test]
async fn legacy_peer_recovers_from_broken_idle_socket_on_retry_safe_describe() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("legacy-recover.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let conn_idx = accepts_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    match req {
                        DaemonRequest::Handshake { .. } => {
                            let _ = writer.write_all(handshake_reply().as_bytes()).await;
                        }
                        DaemonRequest::DescribeSession { session_id } => {
                            let _ = writer
                                .write_all(describe_reply(&session_id).as_bytes())
                                .await;
                            // Drop the first connection immediately after serving 1 request so the
                            // client's pooled socket becomes broken on the next request.
                            if conn_idx == 0 {
                                break;
                            }
                        }
                        other => panic!("unexpected request: {other:?}"),
                    }
                }
            });
        }
    });

    let peer = LegacyPeer::new(socket, vec!["s1".into(), "s2".into()]);
    let first = peer.describe_session("s1").await.unwrap();
    assert_eq!(first.session_id, "s1");

    // Second describe hits the closed idle socket and transparently reconnects.
    let second = peer.describe_session("s2").await.unwrap();
    assert_eq!(second.session_id, "s2");
    assert!(accepts.load(Ordering::SeqCst) >= 2);

    server.abort();
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_handover_describe_pooled() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("legacy-bench.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let handshakes = Arc::new(AtomicUsize::new(0));
    let hs_srv = Arc::clone(&handshakes);
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let hs_srv = Arc::clone(&hs_srv);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: DaemonRequest = serde_json::from_str(&line).unwrap();
                    let reply = match req {
                        DaemonRequest::Handshake { .. } => {
                            hs_srv.fetch_add(1, Ordering::SeqCst);
                            handshake_reply()
                        }
                        DaemonRequest::DescribeSession { session_id } => {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                            describe_reply(&session_id)
                        }
                        _ => continue,
                    };
                    if writer.write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let listed: Vec<String> = (0..32).map(|i| format!("bench-sess-{i:02}")).collect();
    let peer = LegacyPeer::new(socket, listed.clone());
    let t0 = std::time::Instant::now();
    let owners = peer.describe_sessions_for_handover(&listed).await.unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(owners.len(), 32);
    println!(
        "10WH_BENCH legacy_peer_handover_describe sessions=32 elapsed_ms={elapsed_ms:.2} handshakes={}",
        handshakes.load(Ordering::SeqCst)
    );

    server.abort();
}
