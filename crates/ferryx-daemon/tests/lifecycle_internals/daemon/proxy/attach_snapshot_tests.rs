use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::net::UnixListener;

#[tokio::test]
async fn legacy_attach_stream_is_not_counted_when_the_predecessor_cannot_be_reached() {
    let socket_dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let peer = LegacyPeer::new(
        socket_dir.path().join("missing.sock"),
        vec!["stream-unreachable".into()],
    );
    let hub = Arc::new(AgentStateHub::default());
    let states = hub.subscribe("stream-unreachable");
    let (_client, mut writer) = tokio::io::duplex(64);
    let (_input, mut reader) = tokio::io::duplex(64);
    let result = peer
        .attach_and_stream(
            "stream-unreachable",
            None,
            &mut writer,
            &mut reader,
            states,
            hub,
        )
        .await;
    assert!(
        result.is_err(),
        "a missing predecessor socket must fail the attach"
    );
    assert_eq!(
        crate::daemon::perf_counters::attaches_for_test("stream-unreachable"),
        0
    );
}

#[tokio::test]
async fn daemon_session_service_snapshot_uses_attach_snapshot_and_closes_the_legacy_connection() {
    let socket_dir = tempfile::Builder::new()
        .prefix("fx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_path = socket_dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let predecessor = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        assert!(lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .contains("handshake"));
        write
            .write_all(b"{\"type\":\"handshakeOk\",\"version\":6,\"pid\":1,\"epoch\":1}\n")
            .await
            .unwrap();
        let attach: DaemonRequest =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(matches!(
            attach,
            DaemonRequest::Attach { ref session_id, after_sequence: Some(4), .. } if session_id == "legacy-screen"
        ));
        write
                .write_all(b"{\"type\":\"attachOk\",\"epoch\":1,\"sessionId\":\"legacy-screen\",\"startSequence\":1,\"endSequence\":5,\"gap\":null,\"history\":\"aGk=\"}\n")
                .await
                .unwrap();
        // A relay task would keep the connection open waiting for output; EOF here proves
        // the caller dropped both halves once AttachOk was parsed.
        let after_ack = lines.next_line().await.unwrap();
        (after_ack, listener)
    });

    let state_dir = tempfile::tempdir().unwrap();
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(state_dir.path().join("config")),
        Some(state_dir.path().join("auth")),
    );
    daemon
        .session_router
        .add_legacy_peer(Arc::new(LegacyPeer::new(
            socket_path,
            vec!["legacy-screen".into()],
        )));

    let snapshot = RemoteSessionBackend::snapshot_with_sequence(
        daemon.session_service.as_ref(),
        "legacy-screen",
        Some(4),
    )
    .await
    .expect("legacy snapshot");
    assert_eq!(snapshot.history, b"hi");
    assert_eq!(snapshot.history_start_sequence, Some(1));
    assert_eq!(snapshot.history_end_sequence, Some(5));

    let (after_ack, listener) = tokio::time::timeout(Duration::from_secs(3), predecessor)
        .await
        .expect("the legacy connection stayed open after AttachOk")
        .unwrap();
    assert_eq!(after_ack, None, "the caller sent more after AttachOk");
    // One connection only: no second attach was opened for a stream.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "a second legacy connection was opened"
    );
}
