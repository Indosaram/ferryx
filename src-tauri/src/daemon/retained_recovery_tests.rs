use super::*;
use std::os::unix::fs::PermissionsExt;

fn fixture() -> (tempfile::TempDir, Arc<DaemonServer>) {
    let dir = tempfile::Builder::new().prefix("fxrc").tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let daemon = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")), Some(dir.path().join("auth")),
    ));
    (dir, daemon)
}

fn dead_socket(dir: &Path) -> PathBuf {
    let mut process = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = process.id();
    process.wait().unwrap();
    let path = dir.join(format!("legacy-{pid}-1.sock"));
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    path
}

async fn request(daemon: &Arc<DaemonServer>, value: DaemonRequest) -> DaemonResponse {
    let (client, server) = tokio::io::duplex(65536);
    let serving = daemon.clone();
    let task = tokio::spawn(async move { serving.handle_client(server).await });
    let (read, mut write) = tokio::io::split(client);
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    write.write_all(&bytes).await.unwrap();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await.unwrap().unwrap();
    drop(write);
    drop(reader);
    task.await.unwrap();
    serde_json::from_str(&line).unwrap()
}

fn persist_ssh(daemon: &DaemonServer, id: &str) {
    let mut saved = crate::session::PersistedWorkspaceSession { version: 3, ..Default::default() };
    saved.extra.insert("remoteSessions".into(), serde_json::json!([
        handover_persistence_record(id, "existing-target")
    ]));
    crate::session::save_session_to_path(&daemon.remote_sessions_path, &saved).unwrap();
}

#[tokio::test]
async fn retained_recovery_retries_dead_predecessor_without_replacing_ssh_target() {
    let (dir, _) = fixture();
    let (_reads, receiver) = tokio::sync::mpsc::unbounded_channel();
    let (_, inner_reads) = tokio::sync::mpsc::unbounded_channel();
    let helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(inner_reads),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(receiver),
    });
    let terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(RetryConnector(helper.clone()))));
    let daemon = Arc::new(DaemonServer::new_with_terminal_service(
        Some(dir.path().join("config")), Some(dir.path().join("auth")), Some(terminals),
    ));
    persist_ssh(&daemon, "retained-ssh");
    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(dead_socket(dir.path()), vec!["retained-ssh".into()]));
    daemon.session_router.add_legacy_peer(peer);

    let (first, second) = tokio::join!(
        request(&daemon, DaemonRequest::RetryRemoteSession { session_id: "retained-ssh".into() }),
        request(&daemon, DaemonRequest::RetryRemoteSession { session_id: "retained-ssh".into() }),
    );

    assert!(matches!(first, DaemonResponse::RetryRemoteSessionOk), "{first:?}");
    assert!(matches!(second, DaemonResponse::RetryRemoteSessionOk), "{second:?}");
    let mut states = daemon.terminal_service.remote().subscribe("retained-ssh").unwrap();
    tokio::time::timeout(Duration::from_secs(5), states.wait_for(|details|
        details.state == crate::terminal::remote::RemoteConnectionState::Connected
    )).await.unwrap().unwrap();
    let details = daemon.terminal_service.remote().details("retained-ssh").unwrap();
    assert_eq!(details.descriptor.target.backend_session_id, "existing-target");
    assert_eq!(details.descriptor.target.owner_id, "owner");
    assert_eq!(details.descriptor.target.epoch, crate::scoped_contracts::Epoch(1));
    assert_eq!(daemon.terminal_service.remote().list(), vec!["retained-ssh"]);
    assert!(daemon.session_router.find_legacy_peer_for_session("retained-ssh").is_none());
    daemon.restore_remote_sessions_at(daemon.remote_sessions_path.clone()).await.unwrap();
    assert_eq!(daemon.terminal_service.remote().list(), vec!["retained-ssh"]);
    daemon.terminal_service.remote().close("retained-ssh").await.unwrap();
}

#[tokio::test]
async fn retained_recovery_keeps_route_when_predecessor_process_is_alive() {
    let (dir, daemon) = fixture();
    persist_ssh(&daemon, "retained-ssh");
    let path = dir.path().join(format!("legacy-{}-1.sock", std::process::id()));
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    daemon.session_router.add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(path, vec!["retained-ssh".into()])));

    let result = request(&daemon, DaemonRequest::RetryRemoteSession { session_id: "retained-ssh".into() }).await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(!daemon.terminal_service.remote().contains("retained-ssh"));
    assert!(daemon.session_router.find_legacy_peer_for_session("retained-ssh").is_some());
}

#[tokio::test]
async fn retained_recovery_preserves_missing_descriptor_route_without_spawning() {
    let (dir, daemon) = fixture();
    daemon.session_router.add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(dead_socket(dir.path()), vec!["missing".into()])));

    let result = request(&daemon, DaemonRequest::RetryRemoteSession { session_id: "missing".into() }).await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(daemon.terminal_service.list_sessions().is_empty());
    assert!(daemon.session_router.find_legacy_peer_for_session("missing").is_some());
}

#[tokio::test]
async fn retained_recovery_does_not_rearm_a_retired_daemon() {
    let (dir, daemon) = fixture();
    persist_ssh(&daemon, "retained-ssh");
    daemon.session_router.add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
        dead_socket(dir.path()), vec!["retained-ssh".into()],
    )));
    daemon.handover_manager.set_retirement_action(|| {});
    daemon.handover_manager.retire();

    let result = request(&daemon, DaemonRequest::RetryRemoteSession { session_id: "retained-ssh".into() }).await;

    assert!(matches!(result, DaemonResponse::Error { .. }));
    assert!(!daemon.terminal_service.remote().contains("retained-ssh"));
}

#[tokio::test]
async fn retained_recovery_rearms_paired_actor_with_unchanged_remote_identity() {
    let (dir, daemon) = fixture();
    let descriptor: crate::terminal::paired_daemon::Descriptor = serde_json::from_value(serde_json::json!({
        "hostId":"https://relay.example.test/host/retained", "generation":"1",
        "target":{"machineId":"retained","daemonEpoch":"7","sessionId":"existing-paired"},
        "afterSequence":"3"
    })).unwrap();
    let id = crate::remote::machine_protocol::proxy_backend_id(&descriptor.host_id, &descriptor.target).unwrap();
    let path = dir.path().join("paired_descriptors.json");
    std::fs::write(&path, serde_json::to_vec(&serde_json::json!({id.clone():descriptor})).unwrap()).unwrap();
    daemon.terminal_service.paired().set_store_path(path);
    daemon.session_router.add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(dead_socket(dir.path()), vec![id.clone()])));

    let (first, second) = tokio::join!(
        request(&daemon, DaemonRequest::PairedRecoveryOutcome { backend_session_id: id.clone() }),
        request(&daemon, DaemonRequest::PairedRecoveryOutcome { backend_session_id: id.clone() }),
    );

    let outcome = |response| match response {
        DaemonResponse::PairedRecoveryOutcomeResult { outcome: Some(value) } => value,
        other => panic!("recovery did not install an actor: {other:?}"),
    };
    let first = outcome(first);
    let second = outcome(second);
    assert_eq!(first.incarnation, second.incarnation);
    assert_eq!(first.daemon_epoch, "7");
    assert_eq!(daemon.terminal_service.paired().descriptor(&id).unwrap().target, descriptor.target);
    assert_eq!(daemon.terminal_service.paired().list(), vec![id.clone()]);
    daemon.terminal_service.paired().detach(&id).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cooperative_drain_releases_ssh_session_from_draining_predecessor_and_restores_on_successor() {
    let (dir, _) = fixture();
    let (_pred_reads, pred_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, pred_inner_rx) = tokio::sync::mpsc::unbounded_channel();
    let pred_helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(pred_inner_rx),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(pred_rx),
    });
    let pred_terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(pred_helper),
    )));
    let predecessor = Arc::new(DaemonServer::new_with_terminal_service(
        Some(dir.path().join("pred-config")),
        Some(dir.path().join("pred-auth")),
        Some(pred_terminals),
    ));
    let record = handover_persistence_record("drain-ssh", "existing-target");
    let descriptor: crate::terminal::remote::RemoteSessionDescriptor =
        serde_json::from_value(record["descriptor"].clone()).unwrap();
    predecessor
        .terminal_service
        .remote()
        .restore(descriptor)
        .unwrap();
    assert!(predecessor.terminal_service.remote().contains("drain-ssh"));

    // Mark predecessor as draining (after handover commit) with a no-op retirement action.
    let retired_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let retired_flag_clone = Arc::clone(&retired_flag);
    predecessor.handover_manager.set_retirement_action(move || {
        retired_flag_clone.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let legacy_sock = dir.path().join(format!("legacy-{}-1.sock", std::process::id()));
    let listener = tokio::net::UnixListener::bind(&legacy_sock).unwrap();
    let pred_serving = Arc::clone(&predecessor);
    let pred_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            pred_serving.handle_client(stream).await;
        }
    });

    // Put predecessor into draining state.
    predecessor.handover_manager.force_prepared_for_test(legacy_sock.clone());
    predecessor
        .handover_manager
        .commit_handover(&predecessor.terminal_service)
        .unwrap();
    assert!(predecessor.handover_manager.is_draining());

    // Build successor with the same durable remote session descriptor and legacy route.
    let (_succ_reads, succ_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, succ_inner_rx) = tokio::sync::mpsc::unbounded_channel();
    let succ_helper = Arc::new(RetryHelper {
        inner: LiveFakeHelper {
            reads: tokio::sync::Mutex::new(succ_inner_rx),
            written: tokio::sync::watch::channel(Vec::new()).0,
        },
        reads: tokio::sync::Mutex::new(succ_rx),
    });
    let succ_terminals = Arc::new(TerminalService::with_remote_connector_for_test(Arc::new(
        RetryConnector(succ_helper),
    )));
    let successor = Arc::new(DaemonServer::new_with_terminal_service(
        Some(dir.path().join("succ-config")),
        Some(dir.path().join("succ-auth")),
        Some(succ_terminals),
    ));
    persist_ssh(&successor, "drain-ssh");
    let peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        legacy_sock,
        vec!["drain-ssh".into()],
    ));
    successor.session_router.add_legacy_peer(peer);

    let drained = successor
        .session_service
        .drain_retained_sessions(&successor.paired_hosts)
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(5), pred_task).await;

    assert_eq!(drained, 1, "expected 1 retained SSH session to be cooperatively drained");
    assert!(
        !predecessor.terminal_service.remote().contains("drain-ssh"),
        "predecessor must release local ownership of drained SSH session"
    );
    assert!(
        retired_flag.load(std::sync::atomic::Ordering::SeqCst),
        "predecessor must trigger retirement once its last retained session drains"
    );
    assert!(
        successor.terminal_service.remote().contains("drain-ssh"),
        "successor must restore the drained SSH session locally"
    );
    assert!(
        successor.session_router.find_legacy_peer_for_session("drain-ssh").is_none(),
        "legacy route must be pruned after cooperative drain"
    );
    successor.terminal_service.remote().close("drain-ssh").await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cooperative_drain_refuses_when_predecessor_is_not_draining() {
    let (dir, predecessor) = fixture();
    let legacy_sock = dir.path().join(format!("legacy-{}-2.sock", std::process::id()));
    let listener = tokio::net::UnixListener::bind(&legacy_sock).unwrap();
    let pred_serving = Arc::clone(&predecessor);
    let pred_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            pred_serving.handle_client(stream).await;
        }
    });

    let (_dir2, successor) = fixture();
    persist_ssh(&successor, "active-ssh");
    successor.session_router.add_legacy_peer(Arc::new(
        crate::daemon::proxy::LegacyPeer::new(legacy_sock, vec!["active-ssh".into()]),
    ));

    let drained = successor
        .session_service
        .drain_retained_sessions(&successor.paired_hosts)
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(5), pred_task).await;

    assert_eq!(drained, 0);
    assert!(!successor.terminal_service.remote().contains("active-ssh"));
    assert!(successor.session_router.find_legacy_peer_for_session("active-ssh").is_some());
}
