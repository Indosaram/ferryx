use super::*;
use axum::{
    extract::ws::{Message, WebSocketUpgrade},
    routing::{get, post},
    Json, Router,
};
use serde_json::json;

const REMOTE_PID: u32 = 4242;

/// A paired host reached only over the end-to-end encrypted relay. Every binary frame
/// (terminal input) it receives is appended to `received`, so the test reads the host's
/// exact received-byte count.
struct MockHost {
    received: tokio::sync::watch::Receiver<Vec<u8>>,
    /// The query string of every terminal attach, in order.
    attaches: Arc<parking_lot::Mutex<Vec<String>>>,
    relay: crate::paired_host::test_e2e_relay::MockE2eRelay,
}

async fn mock_host() -> MockHost {
    let (received_tx, received) = tokio::sync::watch::channel(Vec::<u8>::new());
    let received_tx = Arc::new(received_tx);
    let attaches = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&attaches);
    let session = || {
        json!({
            "target": {"machineId": "a", "daemonEpoch": "1", "sessionId": "s"},
            "workspaceId": "w", "worktree": null, "cwd": "/fixture", "cols": 80, "rows": 24,
            "running": true, "providerSession": null, "startSequence": "10", "endSequence": "10",
            "pid": REMOTE_PID
        })
    };
    let router = Router::new()
        .route("/api/v1/capabilities", get(|| async {
            Json(json!({"apiVersion": 1, "machineId": "a", "daemonEpoch": "1", "platform": "linux",
                "accessScope": "machine", "permission": "control",
                "capabilities": ["terminalCreateV1", "terminalStreamV1"],
                "limits": {"directoryEntries": 1000, "terminalSessions": 64}}))
        }))
        .route("/api/v1/sessions/s", get(move || async move {
            Json(json!({"status": "running", "session": session()}))
        }))
        .route("/api/v1/socket-ticket", post(|| async { Json(json!({"ticket": "fixture-ticket"})) }))
        .route("/api/v1/terminal/s", get(move |axum::extract::RawQuery(query): axum::extract::RawQuery, ws: WebSocketUpgrade| {
            recorded.lock().push(query.unwrap_or_default());
            let received_tx = Arc::clone(&received_tx);
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    let attached = json!({"type": "attached",
                        "target": {"machineId": "a", "daemonEpoch": "1", "sessionId": "s"},
                        "generation": "7", "cols": 80, "rows": 24, "startSequence": "10",
                        "endSequence": "10", "replayGap": null});
                    if socket.send(Message::Text(attached.to_string().into())).await.is_err() {
                        return;
                    }
                    while let Some(message) = socket.recv().await {
                        match message {
                            Ok(Message::Binary(bytes)) => {
                                received_tx.send_modify(|all| all.extend_from_slice(&bytes));
                            }
                            Ok(Message::Close(_)) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                })
            }
        }));
    let relay = crate::paired_host::test_e2e_relay::MockE2eRelay::spawn("a", router).await;
    MockHost {
        received,
        attaches,
        relay,
    }
}

/// A daemon serving UDS clients with a loopback paired-host inventory paired to `host`,
/// plus a descriptor for the host's session "s".
async fn daemon_with_paired_host(
    root: &Path,
    host: &MockHost,
) -> (
    Arc<DaemonServer>,
    PathBuf,
    crate::terminal::paired_daemon::Descriptor,
    tokio::task::JoinHandle<()>,
) {
    // root stands in for the daemon runtime directory: legacy handover sockets live there,
    // and LegacyPeer refuses a socket whose directory is not 0700 (validate_runtime_socket_path),
    // which would make the successor drop the predecessor's route as unreachable.
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let mut daemon =
        DaemonServer::new_with_paths(Some(data.join("config")), Some(data.join("auth")));
    daemon.paired_hosts =
        crate::paired_host::service::PairedHostService::open_test_loopback(data.join("paired"));
    let view = host.relay.pair(&daemon.paired_hosts).await;
    let descriptor = crate::terminal::paired_daemon::Descriptor {
        host_id: view.host_id,
        generation: view.generation,
        target: crate::remote::machine_protocol::RemoteTerminalTarget {
            machine_id: "a".into(),
            daemon_epoch: crate::scoped_contracts::Epoch(1),
            session_id: "s".into(),
        },
        after_sequence: None,
    };
    let daemon = Arc::new(daemon);
    let socket = root.join("live.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let owner = Arc::clone(&daemon);
    let accept = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let owner = Arc::clone(&owner);
            tokio::spawn(async move { owner.handle_client(stream).await });
        }
    });
    (daemon, socket, descriptor, accept)
}

async fn live_entry(socket: &Path, id: &str) -> crate::daemon::protocol::LiveSessionInfo {
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket.to_owned());
    let sessions = tokio::time::timeout(Duration::from_secs(10), client.describe_live_sessions())
        .await
        .expect("describe_live_sessions timed out")
        .expect("describe_live_sessions failed");
    sessions
        .into_iter()
        .find(|s| s.backend_id == id)
        .expect("paired session missing from inventory")
}

/// Reattach answers as soon as the proxy actor is installed (with a placeholder generation);
/// the actor attaches to the host in the background. Wait for that attach so the live
/// identity the tests assert on (remote pid, connected, controller generation) is the
/// host's and not the pre-attach state.
async fn reattach_attached(
    daemon: &DaemonServer,
    client: &crate::daemon::client::DaemonClient,
    descriptor: crate::terminal::paired_daemon::Descriptor,
) -> (String, crate::scoped_contracts::Epoch) {
    let (id, _placeholder) = client.paired_terminal_reattach(descriptor).await.unwrap();
    let mut outcome = daemon
        .terminal_service
        .paired()
        .subscribe_recovery_outcome(&id)
        .expect("reattach installs a proxy actor");
    let attached = tokio::time::timeout(
        Duration::from_secs(10),
        outcome.wait_for(|outcome| outcome.state == "proxy_attached"),
    )
    .await
    .expect("paired proxy did not attach to the host")
    .expect("paired proxy actor ended before attaching")
    .clone();
    let generation = attached
        .generation
        .expect("an attached proxy holds a controller generation");
    (id, crate::scoped_contracts::Epoch(generation))
}

async fn teardown(
    host: MockHost,
    accept: tokio::task::JoinHandle<()>,
    daemon: Arc<DaemonServer>,
    id: &str,
) {
    let _ = daemon.terminal_service.paired().detach(id).await;
    accept.abort();
    let _ = accept.await;
    host.relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_session_keeps_backend_id_and_remote_pid_across_client_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (daemon, socket, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;

    // First client attaches, observes the session, then disconnects (GUI quit).
    let first = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    let (id, _generation) = reattach_attached(&daemon, &first, descriptor).await;
    let before = live_entry(&socket, &id).await;
    drop(first);

    // A fresh client (GUI relaunch) sees the same live identity.
    let after = live_entry(&socket, &id).await;
    assert_eq!(
        before.kind,
        crate::daemon::protocol::LiveSessionKind::Paired
    );
    assert_eq!(after.backend_id, before.backend_id);
    assert_eq!(before.remote_pid, Some(REMOTE_PID));
    assert_eq!(after.remote_pid, before.remote_pid);
    assert!(after.connected && after.reader_open, "{after:?}");
    assert_eq!(
        after.local_child_pid, None,
        "a remote pid is never a local pid"
    );
    assert_eq!(after.local_child_start_time, None);

    teardown(host, accept, daemon, &id).await;
}

/// Sends `RetryPairedSession` and returns (admitted, owner_unavailable, stale_tuple).
async fn retry_flags(
    client: &crate::daemon::client::DaemonClient,
    id: &str,
    epoch: &str,
    incarnation: &str,
) -> (bool, bool, bool) {
    match client
        .retry_paired_session(id.into(), epoch.into(), incarnation.into(), false)
        .await
        .unwrap()
    {
        DaemonResponse::RetryPairedSessionResult {
            admitted,
            owner_unavailable,
            stale_tuple,
            ..
        } => (admitted, owner_unavailable, stale_tuple),
        other => panic!("unexpected retry answer: {other:?}"),
    }
}

/// An app update, crash or reboot replaces the daemon without a handover: the new one has
/// only the stored descriptors, and the pane still carries what the old daemon told it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_identity_survives_daemon_replacement() {
    let host = mock_host().await;
    let old_root = tempfile::tempdir().unwrap();
    let (old, socket, descriptor, accept) = daemon_with_paired_host(old_root.path(), &host).await;
    let store = old_root.path().join("paired_descriptors.json");
    old.terminal_service.paired().set_store_path(store.clone());
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket);
    let (id, _generation) = reattach_attached(&old, &client, descriptor).await;
    let saved = client.describe_session(&id).await.unwrap();
    let (epoch, incarnation) = (saved.target_epoch.unwrap(), saved.incarnation.unwrap());
    assert_eq!(epoch, "1");
    old.terminal_service
        .paired()
        .flush_descriptors()
        .await
        .unwrap();
    let mut stored: serde_json::Value = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
    old.terminal_service.paired().abort_actor(&id).await;
    accept.abort();
    let _ = accept.await;
    drop((client, old));

    // An older daemon must still be able to load the store: it refuses unknown keys.
    let mut keys: Vec<_> = stored[&id].as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["afterSequence", "generation", "hostId", "target"]);
    // Output had been received before the replacement.
    stored[&id]["afterSequence"] = json!("10");

    let new_root = tempfile::tempdir().unwrap();
    let (new, socket, _descriptor, accept) = daemon_with_paired_host(new_root.path(), &host).await;
    let store = new_root.path().join("paired_descriptors.json");
    fs::write(&store, stored.to_string()).unwrap();
    new.terminal_service.paired().set_store_path(store);
    assert!(!new.terminal_service.paired().contains(&id));
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket);

    assert_eq!(
        retry_flags(&client, "daemon-session:unknown", &epoch, &incarnation).await,
        (false, true, false),
        "nothing is known about this id"
    );
    assert_eq!(
        retry_flags(&client, &id, &epoch, &incarnation).await,
        (true, false, false),
        "the values saved under the old daemon must be admitted by the new one"
    );
    let restored = client.describe_session(&id).await.unwrap();
    assert_eq!(restored.incarnation.as_deref(), Some(incarnation.as_str()));
    assert_eq!(restored.target_epoch.as_deref(), Some(epoch.as_str()));
    assert!(
        restored.running,
        "the retry answers once the proxy attached"
    );
    let other = crate::remote::machine_protocol::proxy_incarnation("daemon-session:other");
    assert_eq!(
        retry_flags(&client, &id, &epoch, &other).await,
        (false, false, true),
        "another session's identity stays refused"
    );
    let attach = host.attaches.lock().last().cloned().unwrap();
    assert!(
        !attach.contains("afterSequence"),
        "an empty daemon must ask for the whole history: {attach}"
    );

    // After a handover the successor has already installed the proxy, which is still dialing.
    let paired = new.terminal_service.paired();
    let descriptor = paired.descriptor(&id).unwrap();
    paired.abort_actor(&id).await;
    new.rearm_paired_proxy(&id, descriptor).unwrap();
    assert_eq!(
        retry_flags(&client, &id, &epoch, &incarnation).await,
        (true, false, false)
    );
    assert!(
        client.describe_session(&id).await.unwrap().running,
        "a retry during the dial answers once the proxy attached"
    );

    teardown(host, accept, new, &id).await;
}

/// Makes daemon a committed predecessor that kept its paired session: prepared on a
/// legacy socket inside root, then committed through the real v5 commit.
async fn commit_predecessor_keeping_retained(daemon: &Arc<DaemonServer>, root: &Path) -> PathBuf {
    let legacy = root.join("legacy-a.sock");
    let listener = tokio::net::UnixListener::bind(&legacy).unwrap();
    Arc::clone(daemon).serve_legacy_handover_socket(listener);
    daemon
        .handover_manager
        .force_prepared_for_test(legacy.clone());
    let (retired_tx, _retired_rx) = std::sync::mpsc::channel::<()>();
    let retired_tx = std::sync::Mutex::new(retired_tx);
    daemon.handover_manager.set_retirement_action(move || {
        let _ = retired_tx.lock().unwrap().send(());
    });
    let manager = Arc::clone(&daemon.handover_manager);
    let service = Arc::clone(&daemon.terminal_service);
    tokio::task::spawn_blocking(move || manager.commit_handover_v5(&service))
        .await
        .unwrap()
        .expect("commit with a retained paired session");
    legacy
}

/// GAP-10: a successful handover leaves a paired session owned and served by the
/// predecessor (Draining); the successor routes to it directly and creates no controller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_predecessor_keeps_serving_its_paired_session_through_the_successor() {
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (daemon, socket, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    let (id, generation) = reattach_attached(&daemon, &client, descriptor).await;
    let before = live_entry(&socket, &id).await;

    let durable = root.path().join("remote_sessions.json");
    daemon
        .persist_remote_sessions_at(durable.clone())
        .await
        .unwrap();
    let legacy = commit_predecessor_keeping_retained(&daemon, root.path()).await;
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    assert_eq!(
        crate::daemon::handover::HandoverManager::recorded_decision(&legacy).unwrap(),
        Some(crate::daemon::handover_transaction::HandoverState::Retired),
        "the durable decision stays Retired while the process drains"
    );
    assert!(
        !daemon.handover_manager.accept_gate_open(),
        "public listeners accept nothing after commit"
    );
    assert!(
        *daemon
            .session_service
            .workspace_service
            .machine_events
            .retirement()
            .borrow(),
        "the commit retires open events sockets so paired holders reconnect to the successor"
    );
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(
        &root.path().join("handover_routes.json"),
    );
    assert!(manifest
        .routes
        .iter()
        .any(|r| r.legacy_socket_path == legacy && r.sessions.contains(&id)));

    // The successor adopts the route and restores nothing for the retained session.
    let successor = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("succ/config")),
        Some(root.path().join("succ/auth")),
    ));
    successor
        .session_router
        .adopt_routes_from_manifest_at(root.path().join("handover_routes.json"))
        .await
        .unwrap();
    // The successor's real restore path, run after the route adoption exactly as the
    // committed candidate does, creates no controller for the retained session.
    successor.restore_remote_sessions_at(durable).await.unwrap();
    assert!(
        successor.terminal_service.remote().list().is_empty(),
        "successor created an SSH controller"
    );
    assert!(
        successor.terminal_service.paired().list().is_empty(),
        "successor created a controller"
    );
    let successor_socket = root.path().join("successor.sock");
    let successor_listener = tokio::net::UnixListener::bind(&successor_socket).unwrap();
    let serving = Arc::clone(&successor);
    let successor_accept = tokio::spawn(async move {
        while let Ok((stream, _)) = successor_listener.accept().await {
            let serving = Arc::clone(&serving);
            tokio::spawn(async move { serving.handle_client(stream).await });
        }
    });

    // Input through the successor's socket reaches the predecessor's actor and the host.
    let mut received = host.received.clone();
    let baseline = received.borrow().len();
    let marker = b"todo8-retained\n".to_vec();
    let through_successor =
        crate::daemon::client::DaemonClient::new_with_socket(successor_socket.clone());
    tokio::time::timeout(
        Duration::from_secs(10),
        through_successor.write_terminal_at_generation(&id, Some(generation.0), marker.clone()),
    )
    .await
    .expect("routed write timed out")
    .expect("routed write accepted");
    tokio::time::timeout(
        Duration::from_secs(10),
        received.wait_for(|all| all.len() >= baseline + marker.len()),
    )
    .await
    .expect("input never reached the host")
    .unwrap();
    // Same backend_session_id and remote_pid, still served by the predecessor.
    let after = live_entry(&socket, &id).await;
    assert_eq!(after.backend_id, before.backend_id);
    assert_eq!(after.remote_pid, before.remote_pid);
    assert!(daemon.terminal_service.paired().contains(&id));

    successor_accept.abort();
    teardown(host, accept, daemon, &id).await;
}

/// After commit a request for a transferred local session returns SESSION_NOT_OWNED on the
/// legacy socket, while the retained paired session keeps being served there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transferred_local_answers_session_not_owned_and_retained_session_is_served() {
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (daemon, socket, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    let (id, _generation) = reattach_attached(&daemon, &client, descriptor).await;
    daemon
        .handover_manager
        .note_transferred_local("local-moved");
    let legacy = commit_predecessor_keeping_retained(&daemon, root.path()).await;

    let on_legacy = crate::daemon::client::DaemonClient::new_with_socket(legacy.clone());
    let moved = on_legacy
        .send_request(DaemonRequest::Write {
            session_id: "local-moved".into(),
            data: b"x".to_vec(),
            expected_conversation_id: None,
        })
        .await;
    match moved {
        Ok(DaemonResponse::Error { code, .. }) => {
            assert_eq!(
                code.as_deref(),
                Some(crate::daemon::handover::SESSION_NOT_OWNED)
            );
        }
        other => panic!("expected SESSION_NOT_OWNED, got {other:?}"),
    }
    let retained = live_entry(&legacy, &id).await;
    assert!(retained.connected, "{retained:?}");
    teardown(host, accept, daemon, &id).await;
}

/// A session the daemon routes but cannot describe is left out of the summaries, and the answer
/// says that it is not complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summaries_that_leave_a_session_out_are_partial() {
    use crate::remote::machine_protocol::Completeness;
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (daemon, socket, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    let (id, _generation) = reattach_attached(&daemon, &client, descriptor).await;
    let legacy = commit_predecessor_keeping_retained(&daemon, root.path()).await;
    let on_legacy = crate::daemon::client::DaemonClient::new_with_socket(legacy);
    let list = || async {
        on_legacy
            .list_session_summaries()
            .await
            .unwrap()
            .expect("the daemon batches summaries")
    };

    let all = list().await;
    assert!(all.sessions.iter().any(|entry| entry.session_id == id));
    assert_eq!(all.completeness, Completeness::Complete);

    daemon.handover_manager.note_transferred_local(&id);
    let rest = list().await;
    assert!(!rest.sessions.iter().any(|entry| entry.session_id == id));
    assert_eq!(rest.completeness, Completeness::Partial);

    teardown(host, accept, daemon, &id).await;
}

/// A committed predecessor that keeps a paired session (Draining) stops its paired-host
/// probe loop, so it never revokes or rewrites the inventory its successor now owns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draining_predecessor_stops_its_paired_host_probe_loop() {
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (daemon, socket, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    let (id, _generation) = reattach_attached(&daemon, &client, descriptor).await;
    let probe = daemon.spawn_paired_host_probe(crate::paired_host::client::ProbeCadence {
        watched: Duration::from_millis(20),
        idle: Duration::from_millis(20),
        absent: Duration::from_millis(20),
    });
    // The loop exits only once its predicate reads false, so while it reads true the
    // loop is still running and the bounded wait below measures the commit alone.
    assert!(DaemonServer::owns_paired_host_inventory(&Arc::downgrade(
        &daemon
    )));
    assert!(!probe.is_finished());
    commit_predecessor_keeping_retained(&daemon, root.path()).await;
    assert_eq!(
        daemon.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Draining
    );
    assert!(!DaemonServer::owns_paired_host_inventory(&Arc::downgrade(
        &daemon
    )));
    // The test and the accept task still hold the server, so only the handover state
    // can end the loop.
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .expect("the probe loop must stop once this daemon is draining")
        .unwrap();
    teardown(host, accept, daemon, &id).await;
}

/// Chained upgrade A -> B -> C: routes are direct. A keeps its session, B commits holding
/// nothing of its own and retires (exit) without waiting for A, C serves A's session through
/// A's own route, and A retires only after the session closes and its route is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chained_upgrade_routes_directly_to_the_generation_that_owns_the_session() {
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (a, socket_a, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;
    let client = crate::daemon::client::DaemonClient::new_with_socket(socket_a.clone());
    let (id, generation) = reattach_attached(&a, &client, descriptor).await;
    let remote_pid = live_entry(&socket_a, &id).await.remote_pid;
    let (a_retired_tx, mut a_retired) = tokio::sync::watch::channel(false);
    let legacy_a = root.path().join("legacy-a.sock");
    Arc::clone(&a).serve_legacy_handover_socket(tokio::net::UnixListener::bind(&legacy_a).unwrap());
    a.handover_manager.force_prepared_for_test(legacy_a.clone());
    a.handover_manager.set_retirement_action(move || {
        a_retired_tx.send_replace(true);
    });
    {
        let manager = Arc::clone(&a.handover_manager);
        let service = Arc::clone(&a.terminal_service);
        tokio::task::spawn_blocking(move || manager.commit_handover_v5(&service))
            .await
            .unwrap()
            .unwrap();
    }
    let manifest_path = root.path().join("handover_routes.json");

    // B: adopted A's route, owns nothing itself.
    let b = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("b/config")),
        Some(root.path().join("b/auth")),
    ));
    b.session_router
        .adopt_routes_from_manifest_at(manifest_path.clone())
        .await
        .unwrap();
    let legacy_b = root.path().join("legacy-b.sock");
    b.handover_manager.force_prepared_for_test(legacy_b.clone());
    let (b_retired_tx, b_retired) = std::sync::mpsc::channel::<()>();
    let b_retired_tx = std::sync::Mutex::new(b_retired_tx);
    b.handover_manager.set_retirement_action(move || {
        let _ = b_retired_tx.lock().unwrap().send(());
    });
    {
        let manager = Arc::clone(&b.handover_manager);
        let service = Arc::clone(&b.terminal_service);
        tokio::task::spawn_blocking(move || manager.commit_handover_v5(&service))
            .await
            .unwrap()
            .unwrap();
    }
    // B counts only its own sessions (none): it retires although A still serves one.
    assert_eq!(
        b.handover_manager.status(),
        crate::daemon::handover::HandoverStatus::Retired
    );
    tokio::task::spawn_blocking(move || b_retired.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("B exits 0 after its commit");
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&manifest_path);
    assert!(
        manifest
            .routes
            .iter()
            .all(|r| r.legacy_socket_path != legacy_b),
        "B wrote a route it does not need"
    );
    assert!(
        manifest
            .routes
            .iter()
            .any(|r| r.legacy_socket_path == legacy_a),
        "A's route was disturbed"
    );

    // C: talks to A directly.
    let c = Arc::new(DaemonServer::new_with_paths(
        Some(root.path().join("c/config")),
        Some(root.path().join("c/auth")),
    ));
    c.session_router
        .adopt_routes_from_manifest_at(manifest_path.clone())
        .await
        .unwrap();
    let peer = c
        .session_router
        .find_legacy_peer_for_session(&id)
        .expect("C routes A's session");
    assert_eq!(peer.socket_path(), legacy_a.as_path());
    assert!(c.terminal_service.paired().list().is_empty());
    let mut received = host.received.clone();
    let baseline = received.borrow().len();
    match peer
        .send_request(&DaemonRequest::RemoteWrite {
            session_id: id.clone(),
            generation: generation.0,
            data: b"chained\n".to_vec(),
        })
        .await
    {
        Ok(DaemonResponse::WriteOk) => {}
        other => panic!("routed write failed: {other:?}"),
    }
    tokio::time::timeout(
        Duration::from_secs(10),
        received.wait_for(|all| all.len() >= baseline + 8),
    )
    .await
    .expect("chained input never reached the host")
    .unwrap();
    assert_eq!(live_entry(&legacy_a, &id).await.remote_pid, remote_pid);
    assert!(
        !*a_retired.borrow(),
        "A must stay while its session is open"
    );

    // Closing A's last session retires A and removes its route.
    a.terminal_service.paired().detach(&id).await.unwrap();
    a.handover_manager
        .check_retirement_if_empty(&a.terminal_service);
    tokio::time::timeout(Duration::from_secs(10), a_retired.wait_for(|done| *done))
        .await
        .expect("A never retired")
        .unwrap();
    let manifest = crate::daemon::manifest::HandoverManifest::load_from_path(&manifest_path);
    assert!(
        manifest
            .routes
            .iter()
            .all(|r| r.legacy_socket_path != legacy_a),
        "A's route outlived A"
    );
    teardown(host, accept, a, &id).await;
}

#[cfg(feature = "local-split-qa")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_write_ack_applies_marker_exactly_once_without_resend() {
    let root = tempfile::tempdir().unwrap();
    let host = mock_host().await;
    let (daemon, socket, descriptor, accept) = daemon_with_paired_host(root.path(), &host).await;
    let attach = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    let (id, generation) = reattach_attached(&daemon, &attach, descriptor).await;
    drop(attach);
    let before = live_entry(&socket, &id).await;
    let mut received = host.received.clone();
    let baseline = received.borrow().len();

    let hold = ferryx_foundation::qa_barrier::write_ack_hold();
    hold.arm(&id);
    let mut applied = hold.subscribe_applied();
    let marker = format!("todo11-marker-{}\n", uuid::Uuid::new_v4()).into_bytes();

    // The writer's acknowledgement is held: it never returns on its own.
    let writer = {
        let client = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
        let (id, marker) = (id.clone(), marker.clone());
        tokio::spawn(async move {
            client
                .write_terminal_at_generation(&id, Some(generation.0), marker)
                .await
        })
    };
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), applied.recv())
            .await
            .expect("write-applied never emitted")
            .unwrap();
        if event.session_id == id {
            break;
        }
    }
    tokio::time::timeout(
        Duration::from_secs(10),
        received.wait_for(|all| all.len() >= baseline + marker.len()),
    )
    .await
    .expect("marker never reached the host")
    .unwrap();
    assert!(!writer.is_finished(), "WriteOk must stay held while armed");

    // Disconnect before the acknowledgement is delivered.
    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    assert!(
        hold.release(&id),
        "connection close leaves the hold armed until released"
    );

    // Reconnect: same identity, and the next write is the next thing the host sees, so a
    // resend of the marker would land between them.
    let after = live_entry(&socket, &id).await;
    assert_eq!(after.backend_id, before.backend_id);
    assert_eq!(after.remote_pid, before.remote_pid);
    assert!(after.connected, "{after:?}");
    let sentinel = b"todo11-sentinel\n".to_vec();
    let next = crate::daemon::client::DaemonClient::new_with_socket(socket.clone());
    tokio::time::timeout(
        Duration::from_secs(10),
        next.write_terminal_at_generation(&id, Some(generation.0), sentinel.clone()),
    )
    .await
    .expect("sentinel write timed out")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        received.wait_for(|all| all.len() >= baseline + marker.len() + sentinel.len()),
    )
    .await
    .expect("sentinel never reached the host")
    .unwrap();

    let all = received.borrow().clone();
    let delivered = &all[baseline..];
    let occurrences = delivered
        .windows(marker.len())
        .filter(|w| *w == marker.as_slice())
        .count();
    assert_eq!(occurrences, 1, "marker must reach the remote exactly once");
    assert_eq!(
        delivered.len(),
        marker.len() + sentinel.len(),
        "host received bytes grew by exactly the marker (+ sentinel): no resend"
    );
    assert_eq!(
        delivered,
        [marker.as_slice(), sentinel.as_slice()].concat().as_slice()
    );

    teardown(host, accept, daemon, &id).await;
}
