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
            let reply =
                crate::daemon::control::ControlReply::Hello(hello(&["Hello", "RequestUpgrade"]));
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
                let frame =
                    crate::daemon::control::to_line(&crate::daemon::control::encode_reply(&reply));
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
