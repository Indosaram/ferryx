use super::*;

#[test]
fn expired_wait_window_never_attempts_or_acquires_instance_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("instance.lock");

    // 1. Even if the lock file is completely free, calling lock_file_with_optional_wait
    // with an already-expired deadline must return Err immediately without acquiring.
    // If expiry were checked after attempt (the bug), try_lock_file would succeed and return Ok.
    let expired_deadline = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(10))
        .unwrap();
    let outcome = lock_file_with_optional_wait(&path, Some(expired_deadline));
    assert!(
        outcome.is_err(),
        "an expired wait window must never acquire the lock, even when free"
    );

    // 2. Predecessor holds lock past the successor's deadline:
    // Successor must wait the full window and timeout with Err.
    let held = try_lock_file(open_secure_lock_file(&path).unwrap()).unwrap();
    let started = std::time::Instant::now();
    let outcome = lock_file_with_optional_wait(
        &path,
        Some(std::time::Instant::now() + std::time::Duration::from_millis(200)),
    );
    assert!(
        outcome.is_err(),
        "successor must timeout when predecessor holds past deadline"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(180),
        "wait must last until deadline, took {:?}",
        started.elapsed()
    );
    drop(held);

    // 3. Without a declared successor deadline, plain startup fails fast on a held lock.
    let held_again = try_lock_file(open_secure_lock_file(&path).unwrap()).unwrap();
    let fast = std::time::Instant::now();
    let immediate = lock_file_with_optional_wait(&path, None);
    assert!(immediate.is_err(), "plain startup must fail on held lock");
    assert!(
        fast.elapsed() < std::time::Duration::from_millis(100),
        "plain startup must fail fast, took {:?}",
        fast.elapsed()
    );
    drop(held_again);

    // 4. Predecessor releases WITHIN deadline: successor acquires successfully.
    // The predecessor releases from the successor's own pre-attempt hook, so this case
    // cannot depend on how quickly a sleeping thread gets scheduled under test load.
    let mut held_third = Some(try_lock_file(open_secure_lock_file(&path).unwrap()).unwrap());
    let mut released = false;
    let acquired = lock_file_with_optional_wait_internal(
        &path,
        Some(std::time::Instant::now() + std::time::Duration::from_millis(400)),
        || {
            if !released {
                released = true;
                drop(held_third.take());
            }
        },
    );
    assert!(
        acquired.is_ok(),
        "successor must acquire lock when predecessor releases within deadline"
    );
    drop(acquired);

    // 5. Pre-check passes with remaining window, but delay before lock crosses deadline:
    // Post-acquisition check deterministically detects late lock, drops it immediately, and returns Err.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
    let late_outcome = lock_file_with_optional_wait_internal(&path, Some(deadline), || {
        std::thread::sleep(std::time::Duration::from_millis(30))
    });
    assert!(
        late_outcome.is_err(),
        "lock acquired past deadline must be dropped and rejected"
    );
    let err_msg = late_outcome.unwrap_err();
    assert!(
        err_msg.contains("after the wait window expired"),
        "must be rejected specifically by the post-acquisition check, got: {err_msg}"
    );
    // Lock must have been dropped, so an immediate unarmed call succeeds.
    assert!(lock_file_with_optional_wait(&path, None).is_ok());
}

#[tokio::test]
async fn restored_remote_descriptor_is_the_desktop_baseline_after_restart() {
    let server = Arc::new(DaemonServer::new());
    let repo = tempfile::tempdir().unwrap();
    assert_eq!(
        server
            .session_service
            .desktop_geometry("restored-baseline-session"),
        None
    );
    let descriptor = serde_json::json!({
        "backendSessionId": "restored-baseline-session",
        "target": {"hostId":"restored-host","ownerId":"owner","epoch":"1","backendSessionId":"restored-target"},
        "config": {"host":{"id":"restored-host","label":"host","hostname":"127.0.0.1","port":1,"source":"manual","authMethod":"agent"},"environment":{"platform":"posix","executor":"sh","version":"test","home":"/tmp","temp":"/tmp","git":true},"helper":{"executable":"/helper","root":"/root"},"projectId":"default","projectPath":"/project","worktree":null,"agentIdentity":null},
        "clientRequestId": "req-restored-baseline",
        "remoteCursor": "1",
        "cols": 132,
        "rows": 43
    });
    let path = repo.path().join("remote_sessions.json");
    let mut persisted = crate::session::PersistedWorkspaceSession {
        version: 3,
        ..Default::default()
    };
    persisted.extra.insert(
        "remoteSessions".into(),
        serde_json::json!([{"descriptor": descriptor, "metadata": null}]),
    );
    crate::session::save_session_to_path(&path, &persisted).unwrap();

    server
        .session_service
        .restore_remote_sessions_at(path)
        .await
        .unwrap();
    assert!(
        server
            .terminal_service
            .remote()
            .contains("restored-baseline-session"),
        "the persisted descriptor must be restored"
    );
    assert_eq!(
        server
            .session_service
            .desktop_geometry("restored-baseline-session"),
        Some((132, 43)),
        "a restart must adopt the persisted descriptor as the desktop baseline"
    );
}

#[tokio::test]
async fn adopted_session_without_desktop_geometry_projects_the_hub_baseline_not_zero() {
    let server = Arc::new(DaemonServer::new());
    let session_id = "adopted-baseline-projection";
    let _rx = server
        .terminal_service
        .output_hub()
        .register_session(session_id);
    server
        .terminal_service
        .output_hub()
        .record_initial_size(session_id, 94, 31);

    assert_eq!(
        server.session_service.desktop_geometry(session_id),
        None,
        "precondition: adoption records no desktop geometry"
    );

    assert_eq!(
        server
            .session_service
            .projection_geometry(session_id, (0, 0)),
        (94, 31),
        "an adopted session must not advertise the 0x0 spawn fingerprint"
    );
}

#[tokio::test]
async fn test_desktop_geometry_restore_lifecycle() {
    use crate::remote::backend::RemoteSessionBackend;

    let server = Arc::new(DaemonServer::new());
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(repo.path())
        .output();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();

    // 1. Spawn a session initially at 80x24.
    let session_id = server
        .handle_spawn(
            "req-restore-1",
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

    let session = server.terminal_service.get_session(&session_id).unwrap();
    assert_eq!(session.get_size(), (80, 24));

    // 2. Desktop resize to 120x30 recorded via request dispatch.
    server.record_desktop_geometry(&session_id, 120, 30);
    server.resize_session(&session_id, 120, 30).await.unwrap();

    assert_eq!(
        server.session_service.desktop_geometry(&session_id),
        Some((120, 30))
    );
    assert_eq!(session.get_size(), (120, 30));

    // 3. Remote resize to 40x20 changes PTY size without overwriting desktop recorded geometry.
    server
        .session_service
        .resize(&session_id, 40, 20)
        .await
        .unwrap();
    assert_eq!(session.get_size(), (40, 20));
    assert_eq!(
        server.session_service.desktop_geometry(&session_id),
        Some((120, 30)),
        "remote resize must not overwrite desktop geometry"
    );

    // 4. restore_desktop_geometry restores PTY back to 120x30.
    server
        .session_service
        .restore_desktop_geometry(&session_id)
        .await
        .unwrap();
    assert_eq!(session.get_size(), (120, 30));

    // 5. restore without a record is a no-op.
    server
        .session_service
        .desktop_geometries
        .lock()
        .remove(&session_id);
    assert_eq!(server.session_service.desktop_geometry(&session_id), None);
    server
        .session_service
        .resize(&session_id, 50, 25)
        .await
        .unwrap();
    assert_eq!(session.get_size(), (50, 25));
    server
        .session_service
        .restore_desktop_geometry(&session_id)
        .await
        .unwrap();
    assert_eq!(session.get_size(), (50, 25));

    // 6. Session close cleans up recorded geometry
    server
        .session_service
        .record_desktop_geometry(&session_id, 120, 30);
    assert_eq!(
        server.session_service.desktop_geometry(&session_id),
        Some((120, 30))
    );
    server.handle_close(&session_id).await.unwrap();
    assert_eq!(
        server.session_service.desktop_geometry(&session_id),
        None,
        "session close must remove desktop geometry record"
    );
}

#[test]
fn terminal_reports_are_not_typing() {
    use crate::daemon::session_service::is_terminal_report;
    assert!(is_terminal_report(b"\x1b[12;40R"));
    assert!(is_terminal_report(b"\x1b[?62;22c"));
    assert!(is_terminal_report(b"\x1b[I"));
    assert!(is_terminal_report(b"\x1b]11;rgb:0000/0000/0000\x1b\\"));
    assert!(!is_terminal_report(b"ls\r"));
    assert!(!is_terminal_report(b"\x1b[A"));
    assert!(!is_terminal_report(b"\x03"));
}

#[tokio::test]
async fn pty_size_follows_the_side_that_typed_last() {
    use crate::remote::backend::RemoteSessionBackend;

    let server = Arc::new(DaemonServer::new());
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(repo.path())
        .output();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-driver-1",
            "default",
            crate::daemon::session_service::SpawnOptions {
                worktree: None,
                cwd: None,
                cols: 82,
                rows: 61,
                shell: None,
            },
            None,
        )
        .await
        .unwrap();
    let session = server.terminal_service.get_session(&session_id).unwrap();
    server.record_desktop_geometry(&session_id, 82, 61);
    let service = &server.session_service;

    // A paired viewer that has not typed cannot resume its size on a desktop-sized session.
    assert!(!service.remote_may_resume_size(&session_id, "air"));

    // Remote typing makes that socket the driver; its resize applies and a desktop resize is held.
    assert!(service.claim_remote_size(&session_id, "air", 1));
    assert!(
        !service.claim_remote_size(&session_id, "air", 1),
        "re-claiming is not a change"
    );
    assert!(service.remote_may_resume_size(&session_id, "air"));
    assert!(!service.remote_may_resume_size(&session_id, "phone"));
    service.resize(&session_id, 50, 67).await.unwrap();
    assert!(!service.desktop_drives_size(&session_id));
    assert_eq!(session.get_size(), (50, 67));

    // Desktop typing takes the size back and restores the desktop geometry.
    service.take_desktop_size(&session_id, b"\x1b[12;40R").await;
    assert_eq!(
        session.get_size(),
        (50, 67),
        "a terminal report is not typing"
    );
    service.take_desktop_size(&session_id, b"x").await;
    assert_eq!(session.get_size(), (82, 61));
    assert!(service.desktop_drives_size(&session_id));
    assert!(!service.remote_may_resume_size(&session_id, "air"));

    // A remote socket that no longer drives does not restore on close.
    assert!(!service.release_remote_size(&session_id, "air", 1));
    assert!(service.claim_remote_size(&session_id, "air", 1));
    assert!(
        !service.release_remote_size(&session_id, "air", 2),
        "another socket of the device does not release"
    );
    assert!(service.release_remote_size(&session_id, "air", 1));

    // The desktop size applies again, and only the device that typed last may resume its own.
    assert!(service.desktop_drives_size(&session_id));
    assert!(service.remote_may_resume_size(&session_id, "air"));
    assert!(!service.remote_may_resume_size(&session_id, "phone"));

    // A viewer replaced by another device leaves its size behind; desktop typing restores it.
    service.resize(&session_id, 50, 67).await.unwrap();
    service.take_desktop_size(&session_id, b"x").await;
    assert_eq!(session.get_size(), (82, 61));
    assert!(!service.remote_may_resume_size(&session_id, "air"));

    server.handle_close(&session_id).await.unwrap();
    assert!(service.size_drivers.lock().get(&session_id).is_none());
}

#[tokio::test]
async fn test_daemon_request_resize_records_desktop_geometry() {
    let server = Arc::new(DaemonServer::new());
    let repo = tempfile::tempdir().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(repo.path())
        .output();
    server
        .handle_register_workspace("default", repo.path().to_str().unwrap())
        .unwrap();
    let session_id = server
        .handle_spawn(
            "req-restore-2",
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

    #[cfg(not(unix))]
    let token = Some(server.transport_token.clone());
    #[cfg(unix)]
    let token = None;

    let hs = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token,
    };
    let mut hs_json = serde_json::to_string(&hs).unwrap();
    hs_json.push('\n');
    write_half.write_all(hs_json.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();
    reader.read_line(&mut line).await.unwrap();

    let req = DaemonRequest::Resize {
        session_id: session_id.clone(),
        cols: 140,
        rows: 45,
    };
    let mut json = serde_json::to_string(&req).unwrap();
    json.push('\n');
    write_half.write_all(json.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let resp: DaemonResponse = serde_json::from_str(line.trim()).unwrap();
    assert!(matches!(resp, DaemonResponse::ResizeOk));

    assert_eq!(
        server.session_service.desktop_geometry(&session_id),
        Some((140, 45)),
        "DaemonRequest::Resize must record desktop geometry"
    );

    drop(reader);
    drop(write_half);
    let _ = server_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn paired_retry_for_a_session_retained_on_the_predecessor_is_answered_by_it() {
    let server = Arc::new(DaemonServer::new());
    let session_id = "daemon-session:retained-paired".to_string();
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("fx-legacy")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("peer.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let peer_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(stream);
                let mut lines = tokio::io::BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let response = match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                        DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: 1,
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: Vec::new(),
                            admission_time_unix_ms: None,
                        },
                        DaemonRequest::RetryPairedSession {
                            daemon_epoch,
                            incarnation,
                            takeover,
                            ..
                        } => {
                            assert_eq!((daemon_epoch.as_str(), incarnation.as_str()), ("7", "inc"));
                            assert!(takeover, "the pane's owner gets the takeover");
                            DaemonResponse::RetryPairedSessionResult {
                                admitted: true,
                                owner_unavailable: false,
                                stale_tuple: false,
                                blocked: false,
                                affirmative_exit: false,
                                blocked_code: None,
                            }
                        }
                        other => {
                            panic!("unexpected request forwarded to the legacy peer: {other:?}")
                        }
                    };
                    let mut json = serde_json::to_string(&response).unwrap();
                    json.push('\n');
                    writer.write_all(json.as_bytes()).await.unwrap();
                    let _ = writer.flush().await;
                }
            });
        }
    });
    // The successor loads the stored descriptor at startup, exactly as on a real handover.
    let store = dir.path().join("paired_descriptors.json");
    std::fs::write(
        &store,
        serde_json::json!({ session_id.clone(): {
            "hostId": "https://relay.example.com/host/host-a", "generation": "1",
            "target": { "machineId": "host-a", "daemonEpoch": "7", "sessionId": "s" },
            "afterSequence": "0",
        }})
        .to_string(),
    )
    .unwrap();
    server.terminal_service.paired().set_store_path(store);
    assert!(server
        .terminal_service
        .paired()
        .descriptor(&session_id)
        .is_some());
    server
        .session_router
        .add_legacy_peer(Arc::new(crate::daemon::proxy::LegacyPeer::new(
            socket,
            vec![session_id.clone()],
        )));
    let (mut client_tx, server_rx) = tokio::io::duplex(4096);
    let s = server.clone();
    let server_handler = tokio::spawn(async move { s.handle_client(server_rx).await });
    let mut hs = serde_json::to_string(&DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: None,
    })
    .unwrap();
    hs.push('\n');
    client_tx.write_all(hs.as_bytes()).await.unwrap();
    let (client_r, mut client_w) = tokio::io::split(client_tx);
    let mut client_lines = tokio::io::BufReader::new(client_r).lines();
    let _ = client_lines.next_line().await.unwrap();
    let mut req = serde_json::to_string(&DaemonRequest::RetryPairedSession {
        backend_session_id: session_id.clone(),
        daemon_epoch: "7".into(),
        incarnation: "inc".into(),
        takeover: true,
    })
    .unwrap();
    req.push('\n');
    client_w.write_all(req.as_bytes()).await.unwrap();
    let resp: DaemonResponse =
        serde_json::from_str(&client_lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(
        matches!(
            resp,
            DaemonResponse::RetryPairedSessionResult {
                admitted: true,
                owner_unavailable: false,
                ..
            }
        ),
        "a retained paired pane must be retried by the daemon that still owns it, got {resp:?}"
    );
    server_handler.abort();
    peer_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn regression_daemon_remote_spawn_2_remote_write_resize_forward_to_legacy_peer() {
    let server = Arc::new(DaemonServer::new());
    let session_id = uuid::Uuid::new_v4().to_string();

    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("fx-legacy")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("peer.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    // LegacyPeer opens a fresh connection (with its own handshake) for every request.
    let peer_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(stream);
                let mut lines = tokio::io::BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let response = match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                        DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: 1,
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: Vec::new(),
                            admission_time_unix_ms: None,
                        },
                        DaemonRequest::RemoteWrite { .. } => DaemonResponse::WriteOk,
                        DaemonRequest::RemoteResize { .. } => DaemonResponse::ResizeOk,
                        _ => panic!("unexpected request forwarded to the legacy peer"),
                    };
                    let mut json = serde_json::to_string(&response).unwrap();
                    json.push('\n');
                    writer.write_all(json.as_bytes()).await.unwrap();
                    let _ = writer.flush().await;
                }
            });
        }
    });

    let legacy_peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        socket,
        vec![session_id.clone()],
    ));
    server.session_router.add_legacy_peer(legacy_peer);

    let (mut client_tx, server_rx) = tokio::io::duplex(4096);
    let s = server.clone();
    let server_handler = tokio::spawn(async move {
        s.handle_client(server_rx).await;
    });

    let hs = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token: None,
    };
    let mut hs_json = serde_json::to_string(&hs).unwrap();
    hs_json.push('\n');
    client_tx.write_all(hs_json.as_bytes()).await.unwrap();
    client_tx.flush().await.unwrap();

    let (client_r, mut client_w) = tokio::io::split(client_tx);
    let mut client_lines = tokio::io::BufReader::new(client_r).lines();
    let _ = client_lines.next_line().await.unwrap();

    let write_req = DaemonRequest::RemoteWrite {
        session_id: session_id.clone(),
        generation: 1,
        data: b"hello".to_vec(),
    };
    let mut json = serde_json::to_string(&write_req).unwrap();
    json.push('\n');
    client_w.write_all(json.as_bytes()).await.unwrap();
    client_w.flush().await.unwrap();

    let resp_line = client_lines.next_line().await.unwrap().unwrap();
    let resp: DaemonResponse = serde_json::from_str(&resp_line).unwrap();
    assert!(matches!(resp, DaemonResponse::WriteOk));

    let resize_req = DaemonRequest::RemoteResize {
        session_id: session_id.clone(),
        generation: 1,
        cols: 120,
        rows: 40,
    };
    let mut json = serde_json::to_string(&resize_req).unwrap();
    json.push('\n');
    client_w.write_all(json.as_bytes()).await.unwrap();
    client_w.flush().await.unwrap();

    let resp_line = client_lines.next_line().await.unwrap().unwrap();
    let resp: DaemonResponse = serde_json::from_str(&resp_line).unwrap();
    assert!(matches!(resp, DaemonResponse::ResizeOk));

    drop(client_w);
    drop(client_lines);
    let _ = server_handler.await;
    peer_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn regression_daemon_remote_spawn_8_retry_remote_session_preserves_structured_error() {
    let server = Arc::new(DaemonServer::new());
    let session_id = uuid::Uuid::new_v4().to_string();

    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .prefix("fx-legacy")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("peer.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();

    let peer_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(stream);
                let mut lines = tokio::io::BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let response = match serde_json::from_str::<DaemonRequest>(&line).unwrap() {
                        DaemonRequest::Handshake { .. } => DaemonResponse::HandshakeOk {
                            version: DAEMON_PROTOCOL_VERSION,
                            pid: 1,
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: Vec::new(),
                            admission_time_unix_ms: None,
                        },
                        DaemonRequest::RetryRemoteSession { .. } => DaemonResponse::Error {
                            message: "ssh host unreachable".to_string(),
                            code: Some("SSH_UNREACHABLE".to_string()),
                            details: None,
                        },
                        _ => panic!("unexpected request forwarded to the legacy peer"),
                    };
                    let mut json = serde_json::to_string(&response).unwrap();
                    json.push('\n');
                    writer.write_all(json.as_bytes()).await.unwrap();
                    let _ = writer.flush().await;
                }
            });
        }
    });

    let legacy_peer = Arc::new(crate::daemon::proxy::LegacyPeer::new(
        socket,
        vec![session_id.clone()],
    ));
    server.session_router.add_legacy_peer(legacy_peer);

    let (mut client_tx, server_rx) = tokio::io::duplex(4096);
    let s = server.clone();
    let server_handler = tokio::spawn(async move {
        s.handle_client(server_rx).await;
    });

    #[cfg(not(unix))]
    let token = Some(server.transport_token.clone());
    #[cfg(unix)]
    let token = None;

    let hs = DaemonRequest::Handshake {
        version: DAEMON_PROTOCOL_VERSION,
        token,
    };
    let mut hs_json = serde_json::to_string(&hs).unwrap();
    hs_json.push('\n');
    client_tx.write_all(hs_json.as_bytes()).await.unwrap();
    client_tx.flush().await.unwrap();

    let (client_r, mut client_w) = tokio::io::split(client_tx);
    let mut client_lines = tokio::io::BufReader::new(client_r).lines();
    let _ = client_lines.next_line().await.unwrap();

    let retry_req = DaemonRequest::RetryRemoteSession { session_id };
    let mut json = serde_json::to_string(&retry_req).unwrap();
    json.push('\n');
    client_w.write_all(json.as_bytes()).await.unwrap();
    client_w.flush().await.unwrap();

    let resp_line = client_lines.next_line().await.unwrap().unwrap();
    let resp: DaemonResponse = serde_json::from_str(&resp_line).unwrap();
    match resp {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(
                code.as_deref(),
                Some("SSH_UNREACHABLE"),
                "RetryRemoteSession must preserve structured error code"
            );
        }
        other => panic!("expected DaemonResponse::Error with code, got: {other:?}"),
    }

    let local_id = uuid::Uuid::new_v4().to_string();
    let missing_project = format!("ssh:{}", uuid::Uuid::new_v4());
    server.session_service.session_metadata.write().insert(
        local_id.clone(),
        crate::daemon::session_service::StoredSessionMeta {
            created_at_unix_ms: None,
            lineage: None,
            spawned_agent: None,
            continuity_not_saved: false,
            machine_session: None,
            client_request_id: "retry-local-validation".into(),
            workspace_id: missing_project.clone(),
            worktree: None,
            cwd: dir.path().to_owned(),
            provider_claim: None,
            spawn_fingerprint: crate::daemon::session_service::SpawnRequestFingerprint {
                workspace_id: missing_project,
                worktree: None,
                cwd: None,
                cols: 80,
                rows: 24,
                shell: None,
                provider_claim: None,
                startup: None,
                requested_session_id: None,
            },
            launch_profile: None,
            pane_name: None,
        },
    );
    let mut json = serde_json::to_string(&DaemonRequest::RetryRemoteSession {
        session_id: local_id,
    })
    .unwrap();
    json.push('\n');
    client_w.write_all(json.as_bytes()).await.unwrap();
    client_w.flush().await.unwrap();
    let response =
        tokio::time::timeout(std::time::Duration::from_secs(2), client_lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    match serde_json::from_str::<DaemonResponse>(&response).unwrap() {
        DaemonResponse::Error { code, .. } => {
            assert_eq!(code.as_deref(), Some("WORKSPACE_NOT_FOUND"));
        }
        other => panic!("expected local validation error, got: {other:?}"),
    }

    drop(client_w);
    drop(client_lines);
    let _ = server_handler.await;
    peer_task.abort();
}

#[test]
fn remote_status_source_skips_frames_that_differ_only_in_cursor() {
    use crate::terminal::remote::{RemoteConnectionState, RemoteSessionDetails};
    let details = RemoteSessionDetails {
        descriptor: crate::terminal::remote::RemoteSessionDescriptor {
            backend_session_id: "s1".to_string(),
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
        state: RemoteConnectionState::Connected,
        generation: 4,
        attempts: 0,
        failure: None,
        replay_gap: None,
        pid: None,
    };
    let (tx, rx) = tokio::sync::watch::channel(details.clone());
    let mut source = StreamStatusSource::Remote {
        updates: rx,
        last_written: None,
    };
    let mut buf = Vec::new();
    assert!(source.write_current_frame("s1", false, &mut buf));
    assert!(
        !buf.is_empty(),
        "the first frame after subscribe is always written"
    );

    let mut next = details.clone();
    for cursor in 1..=100 {
        next.descriptor.remote_cursor = crate::ssh::bridge::RemoteCursor(cursor);
        next.pid = Some(crate::ssh::bridge::RemotePid(cursor as u32));
        tx.send_replace(next.clone());
        assert!(source.write_current_frame("s1", false, &mut buf));
        assert!(
            buf.is_empty(),
            "cursor/pid-only change at {cursor} must not be re-sent"
        );
    }

    next.state = RemoteConnectionState::Reconnecting;
    next.generation = 5;
    tx.send_replace(next.clone());
    assert!(source.write_current_frame("s1", true, &mut buf));
    assert!(!buf.is_empty(), "a state transition must be written");
    assert!(source.write_current_frame("s1", true, &mut buf));
    assert!(buf.is_empty(), "the same transition is written once");

    let mut resubscribed = StreamStatusSource::Remote {
        updates: tx.subscribe(),
        last_written: None,
    };
    assert!(resubscribed.write_current_frame("s1", false, &mut buf));
    assert!(
        !buf.is_empty(),
        "a new stream starts with the current status"
    );
}

#[tokio::test]
async fn test_paired_recovery_outcome_preserves_typed_blocked_reason_on_wire() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let hub = server.terminal_service.output_hub().clone();
    let target = crate::remote::machine_protocol::RemoteTerminalTarget {
        machine_id: "m1".into(),
        daemon_epoch: crate::scoped_contracts::Epoch(1),
        session_id: "s1".into(),
    };
    let descriptor = crate::terminal::paired_daemon::Descriptor {
        host_id: "https://relay.example.com".into(),
        generation: crate::scoped_contracts::Epoch(1),
        target,
        after_sequence: None,
    };
    let mut proxy = crate::terminal::paired_daemon::Proxy::new(descriptor, hub.clone()).unwrap();
    proxy.recovery_failed(&crate::paired_host::client::ClientError::local(
        "PAIRED_HOST_UNAUTHORIZED",
    ));
    let session_id = server.terminal_service.paired().install(proxy).unwrap();

    let (client, server_writer) = tokio::io::duplex(32 * 1024);
    let rx = hub.register_session(&session_id);

    let pump_server = server.clone();
    let pump_session_id = session_id.clone();
    let pump_task = tokio::spawn(async move {
        pump_server
            .pump_session_stream::<_, tokio::io::Empty>(
                SequencedStream {
                    session_id: pump_session_id,
                    rx,
                    hub,
                },
                server_writer,
                None,
                None,
                None,
                StreamMode {
                    control_only: false,
                    binary_output: false,
                    history_as_segments: false,
                },
            )
            .await;
    });

    let mut lines = BufReader::new(client).lines();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
        .await
        .expect("timeout reading frame")
        .expect("read error")
        .expect("eof");
    let msg: DaemonStreamMessage = serde_json::from_str(&frame).expect("valid frame");
    match msg {
        DaemonStreamMessage::RemoteStatus {
            state,
            failure,
            descriptor,
            ..
        } => {
            assert_eq!(
                state,
                crate::terminal::remote::RemoteConnectionState::Disconnected
            );
            let failure = failure.expect("failure must be preserved for blocked state");
            assert_eq!(
                failure.kind,
                crate::terminal::remote::RemoteFailureKind::Disconnected
            );
            assert_eq!(failure.message, "PAIRED_HOST_UNAUTHORIZED");
            assert!(descriptor.is_some());
        }
        other => panic!("expected RemoteStatus, got: {other:?}"),
    }
    // Verify sequenced Output frames flow directly through the same pump without a duplex wrapper.
    server
        .terminal_service
        .output_hub()
        .publish(&session_id, b"hello-paired".to_vec());
    let output_frame = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
        .await
        .expect("timeout reading output frame")
        .expect("read error")
        .expect("eof");
    let output_msg: DaemonStreamMessage =
        serde_json::from_str(&output_frame).expect("valid output frame");
    match output_msg {
        DaemonStreamMessage::Output { data, .. } => {
            assert_eq!(data.as_ref(), b"hello-paired");
        }
        other => panic!("expected Output after RemoteStatus, got: {other:?}"),
    }
    pump_task.abort();
}

/// The text of a chunk that also reports a gap is output like any other.
#[tokio::test]
async fn a_chunk_with_a_gap_and_text_sends_both() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(DaemonServer::new_with_paths(
        Some(dir.path().join("config")),
        Some(dir.path().join("auth")),
    ));
    let hub = server.terminal_service.output_hub().clone();
    let _own = hub.register_session("gap-text");
    let (chunks, rx) = tokio::sync::broadcast::channel(4);
    let (client, server_writer) = tokio::io::duplex(32 * 1024);
    let pump_server = server.clone();
    let pump_task = tokio::spawn(async move {
        pump_server
            .pump_session_stream::<_, tokio::io::Empty>(
                SequencedStream {
                    session_id: "gap-text".into(),
                    rx,
                    hub,
                },
                server_writer,
                None,
                None,
                None,
                StreamMode {
                    control_only: false,
                    binary_output: false,
                    history_as_segments: false,
                },
            )
            .await;
    });
    chunks
        .send(crate::terminal::output_hub::OutputChunk {
            sequence: 9,
            bytes: b"after the gap".to_vec().into(),
            metrics_read_unix_micros: None,
            replay_gap: Some(crate::terminal::output_hub::ReplayGap {
                requested_after_sequence: 2,
                available_from_sequence: 9,
            }),
        })
        .unwrap();

    let mut lines = BufReader::new(client).lines();
    let mut frames = Vec::new();
    for _ in 0..2 {
        let line = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
            .await
            .expect("a frame in time")
            .unwrap()
            .expect("the stream is open");
        frames.push(line);
    }
    assert!(matches!(
        serde_json::from_str(&frames[0]).unwrap(),
        DaemonStreamMessage::Gap {
            available_from_sequence: 9,
            ..
        }
    ));
    match serde_json::from_str(&frames[1]).unwrap() {
        DaemonStreamMessage::Output { sequence, data, .. } => {
            assert_eq!((sequence, data.as_ref()), (9, &b"after the gap"[..]));
        }
        other => panic!("expected the text of the chunk, got: {other:?}"),
    }
    pump_task.abort();
}
