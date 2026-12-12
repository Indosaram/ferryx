use super::*;
#[cfg(unix)]
use crate::ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};
use crate::ssh::{SshAuthMethod, SshHost, SshHostSource};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tempfile::TempDir;

#[test]
fn ssh_reconnect_safety_setup_error_preserves_structured_fields() {
    // Given: setup failed with a machine-readable code and diagnostic details.
    let expected = IpcError::new(crate::ipc::IpcErrorCode::IoError, "opaque diagnostic")
        .with_details(serde_json::json!({"stage": "transport", "exitCode": 255}));
    // When: the error crosses the bridge boundary.
    let converted = BridgeError::from(expected.clone());
    // Then: the runtime can classify the original fields without parsing prose.
    match converted {
        BridgeError::SshSetup(actual) => assert_eq!(actual, expected),
        other => panic!("Setup error lost its structured fields: {other:?}"),
    }
}

fn helper_binary_path() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let debug_path = manifest_dir.join(format!(
        "../remote-helper/target/debug/ferryx-remote-helper{}",
        std::env::consts::EXE_SUFFIX,
    ));
    assert!(
        debug_path.is_file(),
        "ferryx-remote-helper debug binary must exist at {}",
        debug_path.display()
    );
    debug_path.canonicalize().unwrap_or(debug_path)
}

#[cfg(not(unix))]
fn sample_host(id: &str) -> SshHost {
    SshHost {
        os: None,
        id: id.to_string(),
        label: "test-host".to_string(),
        hostname: "127.0.0.1".to_string(),
        username: None,
        port: None,
        identity_file: None,
        jump_host: None,
        source: SshHostSource::Config,
        auth_method: SshAuthMethod::Agent,
        disabled: None,
        shell: None,
    }
}

#[cfg(unix)]
fn sample_env() -> RemoteEnvironment {
    RemoteEnvironment {
        os: None,
        platform: RemotePlatform::Posix,
        executor: RemoteExecutor::Sh,
        version: "Darwin 25.6".to_string(),
        home: "/tmp".to_string(),
        temp: "/tmp".to_string(),
        git: true,
    }
}

#[cfg(not(unix))]
async fn loopback_ssh_available() -> bool {
    let mut child = match tokio::process::Command::new("ssh")
        .args([
            "-n",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "UpdateHostKeys=no",
            "-o",
            "ConnectTimeout=2",
            "127.0.0.1",
            "exit 0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };

    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

struct TestFixture {
    _dir: TempDir,
    root: PathBuf,
    project_dir: PathBuf,
    host_id: String,
    helper_bin: PathBuf,
    daemon_child: std::sync::Mutex<Option<std::process::Child>>,
}

impl TestFixture {
    /// Spawns an owned Child daemon with immediate RAII guard construction.
    /// Readiness is observed via a bounded channel from a background reader thread.
    /// Any timeout or panic immediately kills the child to unblock the thread and prevent leaks.
    fn new(name: &str) -> Self {
        let helper_bin = helper_binary_path();
        let dir = tempfile::tempdir().expect("create tempdir");
        let root = dir.path().join("state");
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(&root).expect("create state dir");
        std::fs::create_dir_all(&project_dir).expect("create project dir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&project_dir, std::fs::Permissions::from_mode(0o700));
        }

        let host_id = format!("test-{name}-{}", uuid::Uuid::new_v4());

        // Spawn owned child daemon directly
        let mut child = std::process::Command::new(&helper_bin)
            .args([
                "daemon",
                "--root",
                root.to_str().unwrap(),
                "--host-id",
                &host_id,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn owned helper daemon child");

        let stdout = child.stdout.take().expect("child stdout");

        // Construct RAII fixture immediately so any failure drops and reaps the child
        let fixture = Self {
            _dir: dir,
            root,
            project_dir,
            host_id,
            helper_bin,
            daemon_child: std::sync::Mutex::new(Some(child)),
        };

        // Bounded channel to receive readiness from reader thread
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            let res = reader.read_line(&mut line).map(|_| line);
            let _ = tx.send(res);
        });

        // Bounded wait on readiness event (5 seconds)
        let ready_res = rx.recv_timeout(Duration::from_secs(5));
        match ready_res {
            Ok(Ok(line)) if line.contains("\"event\":\"ready\"") => {
                let _ = reader_thread.join();
                fixture
            }
            Ok(Ok(other_line)) => {
                drop(fixture);
                let _ = reader_thread.join();
                panic!("daemon output did not contain ready event: {other_line}");
            }
            Ok(Err(e)) => {
                drop(fixture);
                let _ = reader_thread.join();
                panic!("failed to read daemon readiness: {e}");
            }
            Err(e) => {
                // Timeout: dropping fixture kills the child, unblocking the reader thread
                drop(fixture);
                let _ = reader_thread.join();
                panic!("timed out waiting for daemon ready event: {e}");
            }
        }
    }

    fn spawn_bridge_connection(&self) -> BridgeConnection {
        let child = tokio::process::Command::new(&self.helper_bin)
            .args(["bridge", "--stdio", "--root", self.root.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn test bridge process");
        BridgeConnection::from_child(child).expect("create BridgeConnection")
    }

    async fn create_client(&self) -> SshBridgeClient {
        let control = self.spawn_bridge_connection();
        let reader = self.spawn_bridge_connection();
        SshBridgeClient::from_connections(control, reader, &self.host_id)
            .await
            .expect("create SshBridgeClient")
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.daemon_child.lock() {
            if let Some(mut child) = guard.take() {
                // The daemon's PTY shells and their ConPTY hosts outlive a plain kill on Windows and
                // keep burning CPU for the rest of the suite. End the whole tree while the daemon is
                // still alive to anchor it.
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/T", "/F", "/PID", &child.id().to_string()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

#[tokio::test]
async fn ssh_bridge_handshake_verifies_host_and_epoch() {
    let fixture = TestFixture::new("handshake");
    let mut conn = fixture.spawn_bridge_connection();
    let handshake = conn.handshake().await.expect("handshake");

    assert_eq!(handshake.protocol, 1);
    assert_eq!(handshake.host_id, fixture.host_id);
    assert!(handshake.capabilities.iter().any(|c| c == "sshHelperV1"));
    assert!(!handshake.owner_id.is_empty());
    assert!(handshake.epoch.0 > 0);

    conn.close().await.expect("close connection");
}

#[tokio::test]
async fn ssh_bridge_frame_framing_roundtrip_and_size_bounds() {
    // 1. Verify valid frame under 1 MiB round-trips
    let mut buffer = Vec::new();
    let test_val = json!({ "key": "value", "number": 42 });
    write_frame_async(&mut buffer, &test_val, Duration::from_secs(2))
        .await
        .expect("write_frame");

    assert!(buffer.len() > 4);
    let mut slice = &buffer[..];
    let decoded = read_frame_async(&mut slice, Duration::from_secs(2))
        .await
        .expect("read_frame");
    assert_eq!(decoded, Some(test_val));

    // 2. Verify frame > 1 MiB is rejected on write
    let huge_str = "x".repeat(MAX_FRAME + 1);
    let huge_val = json!({ "payload": huge_str });
    let mut sink = Vec::new();
    let write_err = write_frame_async(&mut sink, &huge_val, Duration::from_secs(2)).await;
    assert!(matches!(write_err, Err(BridgeError::FrameTooLarge(_))));

    // 3. Verify oversized length header is rejected on read
    let oversized_len: u32 = (MAX_FRAME as u32) + 10;
    let mut bad_header = oversized_len.to_be_bytes().to_vec();
    bad_header.extend_from_slice(&[0u8; 100]);
    let mut bad_slice = &bad_header[..];
    let read_err = read_frame_async(&mut bad_slice, Duration::from_secs(2)).await;
    assert!(matches!(read_err, Err(BridgeError::FrameTooLarge(_))));
}

#[tokio::test]
async fn ssh_bridge_target_expired_fails_explicitly_never_spawns() {
    let fixture = TestFixture::new("target-expired");
    let client = fixture.create_client().await;

    // 1. Host mismatch fails validation
    let wrong_host_target = TargetRef {
        host_id: "other-host".to_string(),
        owner_id: client.owner_id().to_string(),
        epoch: client.epoch(),
        backend_session_id: "session-1".to_string(),
    };
    let err = client.reattach(&wrong_host_target).await.unwrap_err();
    assert!(matches!(err, BridgeError::TargetExpired { .. }));

    // 2. Owner mismatch fails validation
    let wrong_owner_target = TargetRef {
        host_id: client.host_id().to_string(),
        owner_id: "wrong-owner-uuid".to_string(),
        epoch: client.epoch(),
        backend_session_id: "session-1".to_string(),
    };
    let err = client.reattach(&wrong_owner_target).await.unwrap_err();
    assert!(matches!(err, BridgeError::TargetExpired { .. }));

    // 3. Epoch mismatch fails validation
    let wrong_epoch_target = TargetRef {
        host_id: client.host_id().to_string(),
        owner_id: client.owner_id().to_string(),
        epoch: Epoch(client.epoch().0 + 999),
        backend_session_id: "session-1".to_string(),
    };
    let err = client.reattach(&wrong_epoch_target).await.unwrap_err();
    assert!(matches!(err, BridgeError::TargetExpired { .. }));

    // 4. Correct identity but non-existent backendSessionId returns TargetNotFound
    let missing_session_target = TargetRef {
        host_id: client.host_id().to_string(),
        owner_id: client.owner_id().to_string(),
        epoch: client.epoch(),
        backend_session_id: "nonexistent-session".to_string(),
    };
    let err = client.reattach(&missing_session_target).await.unwrap_err();
    assert!(matches!(err, BridgeError::TargetNotFound));

    client.close().await.expect("close client");
}

#[test]
fn ssh_bridge_handshake_independently_validates_configured_host_and_target_identity() {
    let handshake = HandshakeResult {
        protocol: 1,
        capabilities: vec!["sshHelperV1".into()],
        host_id: "host-live".into(),
        owner_id: "owner-live".into(),
        epoch: Epoch(12345),
        os: "linux".into(),
        arch: "x86_64".into(),
    };

    // 1. Configured host mismatch returns HostMismatch
    let err = validate_target_handshake(&handshake, "host-configured-different", None).unwrap_err();
    assert!(matches!(err, BridgeError::HostMismatch { .. }));

    // 2. Matching host without target passes
    assert!(validate_target_handshake(&handshake, "host-live", None).is_ok());

    // 3. Target with mismatched host returns TargetExpired
    let bad_host_target = TargetRef {
        host_id: "host-stale".into(),
        owner_id: "owner-live".into(),
        epoch: Epoch(12345),
        backend_session_id: "s1".into(),
    };
    let err =
        validate_target_handshake(&handshake, "host-live", Some(&bad_host_target)).unwrap_err();
    assert!(matches!(err, BridgeError::TargetExpired { .. }));

    // 4. Target with mismatched owner returns TargetExpired
    let bad_owner_target = TargetRef {
        host_id: "host-live".into(),
        owner_id: "owner-stale".into(),
        epoch: Epoch(12345),
        backend_session_id: "s1".into(),
    };
    let err =
        validate_target_handshake(&handshake, "host-live", Some(&bad_owner_target)).unwrap_err();
    assert!(matches!(err, BridgeError::TargetExpired { .. }));

    // 5. Target with mismatched epoch returns TargetExpired
    let bad_epoch_target = TargetRef {
        host_id: "host-live".into(),
        owner_id: "owner-live".into(),
        epoch: Epoch(99999),
        backend_session_id: "s1".into(),
    };
    let err =
        validate_target_handshake(&handshake, "host-live", Some(&bad_epoch_target)).unwrap_err();
    assert!(matches!(err, BridgeError::TargetExpired { .. }));

    // 6. Matching target passes
    let good_target = TargetRef {
        host_id: "host-live".into(),
        owner_id: "owner-live".into(),
        epoch: Epoch(12345),
        backend_session_id: "s1".into(),
    };
    assert!(validate_target_handshake(&handshake, "host-live", Some(&good_target)).is_ok());
}

#[tokio::test]
async fn ssh_bridge_target_mismatch_on_describe_or_read_is_rejected() {
    let fixture = TestFixture::new("target-mismatch");
    let client = fixture.create_client().await;

    client
        .project_register("proj-mismatch", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    let spawned = client
        .pty_spawn(&SpawnParams {
            project_id: "proj-mismatch".into(),
            worktree: Some(".".into()),
            cols: Some(80),
            rows: Some(24),
            program: None,
            args: None,
            env: None,
            client_request_id: Some("req-mismatch-test".into()),
            agent_integration: None,
        })
        .await
        .expect("pty_spawn");

    let mut conn = fixture.spawn_bridge_connection();
    let _ = conn.handshake().await.expect("handshake");

    // Attempt describe with a target whose backendSessionId is mismatched
    let mismatched_target = TargetRef {
        host_id: spawned.target.host_id.clone(),
        owner_id: spawned.target.owner_id.clone(),
        epoch: spawned.target.epoch,
        backend_session_id: "different-id".into(),
    };

    let desc_err = conn.pty_describe(&mismatched_target).await.unwrap_err();
    assert!(matches!(desc_err, BridgeError::TargetNotFound));

    conn.close().await.expect("close connection");
    client.pty_stop(&spawned.target).await.expect("pty_stop");
    client.close().await.expect("close client");
}

#[tokio::test]
async fn ssh_bridge_independent_read_does_not_block_control() {
    let fixture = TestFixture::new("independent-streams");
    let client = fixture.create_client().await;

    client
        .project_register("proj-1", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    #[cfg(unix)]
    let program = Some("/bin/cat".to_string());
    #[cfg(windows)]
    let program = None;

    let spawned = client
        .pty_spawn(&SpawnParams {
            project_id: "proj-1".into(),
            worktree: Some(".".into()),
            cols: Some(80),
            rows: Some(24),
            program,
            args: Some(vec![]),
            env: None,
            client_request_id: Some("req-stream-test".into()),
            agent_integration: None,
        })
        .await
        .expect("pty_spawn");

    let target = spawned.target;

    // In a background task, issue a long-poll pty_read with 4000ms wait
    let client_for_read = client.clone();
    let target_for_read = target.clone();
    let (reader_locked_tx, reader_locked_rx) = tokio::sync::oneshot::channel();
    let (release_reader_tx, release_reader_rx) = tokio::sync::oneshot::channel();
    let read_handle = tokio::spawn(async move {
        let mut reader = client_for_read.reader.lock().await;
        reader_locked_tx.send(()).expect("notify reader ownership");
        let result = reader
            .pty_read(&target_for_read, RemoteCursor(0), 4000)
            .await;
        release_reader_rx.await.expect("release reader ownership");
        result
    });

    tokio::time::timeout(Duration::from_secs(5), reader_locked_rx)
        .await.expect("reader must acquire its connection")
        .expect("reader ownership notification");

    let start = std::time::Instant::now();
    let write_res = tokio::time::timeout(
        Duration::from_millis(500),
        client.pty_write(&target, b"hello-independent-channel\n"),
    ).await;
    let elapsed = start.elapsed();
    release_reader_tx.send(()).expect("release reader after write");
    let write_res = write_res.expect("write must not wait for the reader connection");

    assert!(write_res.is_ok(), "write must succeed: {write_res:?}");
    assert!(
        elapsed < Duration::from_millis(500),
        "write took {elapsed:?}, should have completed without waiting for read"
    );

    let mut read_res = read_handle
        .await
        .expect("join read task")
        .expect("pty_read");
    // ConPTY can first request the terminal's cursor position instead of
    // returning the input echo. Act as the terminal and consume the stream
    // until the marker arrives, rather than assuming one read is one line.
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut decoded = Vec::new();
        loop {
            let chunk = read_res.decoded_bytes();
            decoded.extend_from_slice(&chunk);
            if String::from_utf8_lossy(&decoded).contains("hello-independent-channel") {
                break;
            }
            assert!(!read_res.exited, "PTY exited before echo: {read_res:?}");
            if decoded.windows(4).any(|bytes| bytes == b"\x1b[6n") {
                client.pty_write(&target, b"\x1b[1;1R").await.expect("cursor report");
                decoded.clear();
            }
            read_res = client.pty_read(&target, read_res.cursor, 4000).await.expect("read echo");
        }
    }).await.expect("input echo must arrive within five seconds");

    // Cursor must be canonical u64
    assert!(read_res.cursor.as_u64() > 0);

    client.pty_stop(&target).await.expect("pty_stop");
    client.close().await.expect("close client");
}

#[tokio::test]
async fn ssh_bridge_remote_pid_does_not_expose_signal_target() {
    let pid = RemotePid(99999);
    assert_eq!(pid.as_u32(), 99999);
    assert_eq!(format!("{pid}"), "99999");

    let json_val = serde_json::to_value(pid).expect("serialize");
    assert_eq!(json_val, json!(99999));

    let deserialized: RemotePid = serde_json::from_value(json_val).expect("deserialize");
    assert_eq!(deserialized, pid);
}

#[tokio::test]
async fn ssh_bridge_cursor_canonical_decimal_u64_parsing() {
    let c = RemoteCursor(12345);
    assert_eq!(c.as_u64(), 12345);
    assert_eq!(*c, 12345);
    assert_eq!(format!("{c}"), "12345");

    // Deserialization accepts canonical string
    let parsed: RemoteCursor = serde_json::from_str("\"12345\"").expect("parse canonical str");
    assert_eq!(parsed, c);

    // Deserialization accepts non-negative integer
    let parsed_int: RemoteCursor = serde_json::from_str("12345").expect("parse int");
    assert_eq!(parsed_int, c);

    // Rejects non-canonical or negative strings
    assert!(serde_json::from_str::<RemoteCursor>("\"0123\"").is_err());
    assert!(serde_json::from_str::<RemoteCursor>("\"-1\"").is_err());
    assert!(serde_json::from_str::<RemoteCursor>("\"abc\"").is_err());
    assert!(serde_json::from_str::<RemoteCursor>("-5").is_err());
}

#[tokio::test]
async fn ssh_bridge_spawn_retry_requires_matching_client_request_id() {
    let fixture = TestFixture::new("spawn-retry");
    let client = fixture.create_client().await;

    client
        .project_register("proj-retry", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    let params = SpawnParams {
        project_id: "proj-retry".into(),
        worktree: Some(".".into()),
        cols: Some(80),
        rows: Some(24),
        program: None,
        args: None,
        env: None,
        client_request_id: Some("req-stable-123".into()),
        agent_integration: None,
    };

    let first = client.pty_spawn(&params).await.expect("first spawn");

    let second = client
        .pty_spawn_retry(&params, "req-stable-123")
        .await
        .expect("retry spawn");

    assert_eq!(first.target, second.target);
    assert_eq!(first.pid, second.pid);

    let mismatch_err = client
        .pty_spawn_retry(&params, "wrong-req-id")
        .await
        .unwrap_err();
    assert!(matches!(mismatch_err, BridgeError::Protocol(_)));

    let mut conflict_params = params.clone();
    conflict_params.cols = Some(120);
    let conflict_err = client.pty_spawn(&conflict_params).await.unwrap_err();
    assert!(
        matches!(conflict_err, BridgeError::Remote(ref msg) if msg.contains("REQUEST_CONFLICT")),
        "expected REQUEST_CONFLICT, got {conflict_err:?}"
    );

    client.pty_stop(&first.target).await.expect("pty_stop");
    client.close().await.expect("close client");
}

#[tokio::test]
async fn ssh_bridge_single_attempt_write_does_not_queue() {
    let fixture = TestFixture::new("single-attempt");
    let client = fixture.create_client().await;

    let fake_target = TargetRef {
        host_id: client.host_id().to_string(),
        owner_id: client.owner_id().to_string(),
        epoch: client.epoch(),
        backend_session_id: "fake-session".to_string(),
    };

    client.close().await.expect("close client");

    let write_err = client.pty_write(&fake_target, b"fail").await.unwrap_err();
    assert!(matches!(write_err, BridgeError::ConnectionClosed));

    let stop_err = client.pty_stop(&fake_target).await.unwrap_err();
    assert!(matches!(stop_err, BridgeError::ConnectionClosed));
}

#[tokio::test]
async fn ssh_bridge_lifecycle_poison_on_timeout_cancel_and_eof_reaping() {
    let fixture = TestFixture::new("lifecycle-reaping");

    // Spawn a real session so pty.read legitimately blocks on the remote helper
    let client = fixture.create_client().await;
    client
        .project_register("proj-life", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    #[cfg(unix)]
    let program = Some("/bin/cat".to_string());
    #[cfg(windows)]
    let program = None;

    let spawned = client
        .pty_spawn(&SpawnParams {
            project_id: "proj-life".into(),
            worktree: Some(".".into()),
            cols: Some(80),
            rows: Some(24),
            program,
            args: Some(vec![]),
            env: None,
            client_request_id: Some("req-life-test".into()),
            agent_integration: None,
        })
        .await
        .expect("pty_spawn");

    // Part A: Timeout poisons connection, preventing subsequent writes/misassociations
    let mut conn = fixture.spawn_bridge_connection();
    let _ = conn.handshake().await.expect("handshake");

    // Trigger a timeout on a request that blocks waiting for cat output (waitMs = 5000, client timeout = 20ms)
    let timeout_err = conn
        .request(
            "pty.read",
            json!({
                "target": spawned.target,
                "cursor": "1",
                "waitMs": 5000
            }),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(timeout_err, BridgeError::Timeout(_)),
        "expected Timeout, got: {timeout_err:?}"
    );

    // Next request must fail immediately with ConnectionClosed without writing/reading
    let next_err = conn
        .request("handshake", json!({}), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(matches!(next_err, BridgeError::ConnectionClosed));

    // Calling close on a poisoned connection is idempotent and reaps child
    conn.close().await.expect("close poisoned connection");

    // Part B: Cancelled in-flight request then drop reaps child process
    let mut conn_cancel = fixture.spawn_bridge_connection();
    let _ = conn_cancel.handshake().await.expect("handshake");
    #[cfg(unix)]
    let child_pid = conn_cancel.child_id().expect("child PID must be known");

    // Start an in-flight request and cancel it mid-flight by dropping the future
    {
        let cancel_future = conn_cancel.request(
            "pty.read",
            json!({ "target": spawned.target, "cursor": "1", "waitMs": 5000 }),
            Duration::from_secs(10),
        );
        tokio::select! {
            _ = cancel_future => panic!("request should not complete"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {},
        }
    }

    // Next request must fail immediately because connection was poisoned before I/O
    let next_err = conn_cancel
        .request("handshake", json!({}), Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(next_err, BridgeError::ConnectionClosed));

    // Dropping conn_cancel must kill and reap the child process
    drop(conn_cancel);

    // Verify child process was reaped and is not lingering
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut reaped = false;
        while std::time::Instant::now() < deadline {
            let res = std::process::Command::new("ps")
                .args(["-p", &child_pid.to_string(), "-o", "pid="])
                .output();
            if let Ok(output) = res {
                if !output.status.success() || output.stdout.trim_ascii().is_empty() {
                    reaped = true;
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
        assert!(reaped, "child PID {child_pid} must be reaped after drop");
    }

    // Part C: Closed-on-EOF then close cleans up idempotently without hanging
    let mut conn_eof = fixture.spawn_bridge_connection();
    let _ = conn_eof.handshake().await.expect("handshake");
    #[cfg(unix)]
    let eof_pid = conn_eof.child_id().expect("eof child PID");

    // Close stdin of the child to trigger EOF on stdout
    drop(conn_eof.writer.take());

    // Next request will hit EOF on read
    let eof_err = conn_eof
        .request("handshake", json!({}), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(
        matches!(
            eof_err,
            BridgeError::ProcessExited { .. } | BridgeError::ConnectionClosed
        ),
        "expected ProcessExited or ConnectionClosed, got: {eof_err:?}"
    );

    // close() after EOF must be idempotent and cleanly reap child without hanging
    conn_eof.close().await.expect("close after EOF");

    #[cfg(unix)]
    {
        let res = std::process::Command::new("ps")
            .args(["-p", &eof_pid.to_string(), "-o", "pid="])
            .output();
        if let Ok(output) = res {
            assert!(
                !output.status.success() || output.stdout.trim_ascii().is_empty(),
                "child PID {eof_pid} must be reaped after close"
            );
        }
    }

    client.pty_stop(&spawned.target).await.expect("pty_stop");
    client.close().await.expect("close client");
}

/// Marker for the child half of the live loopback SSH test, whose PATH leads with the fixture's
/// `ssh` wrapper.
#[cfg(unix)]
const LOOPBACK_SSH_FIXTURE: &str = "FERRYX_LOOPBACK_SSH_FIXTURE";

/// Loopback `sshd` probing: macOS ships it at `/usr/sbin/sshd`, Linux distributions use
/// `/usr/sbin`, `/usr/local/sbin`, or `/sbin`, so probe the known locations and fall back to
/// PATH resolution.
#[cfg(unix)]
fn sshd_binary() -> PathBuf {
    let candidates = ["/usr/sbin/sshd", "/usr/local/sbin/sshd", "/sbin/sshd"];
    for candidate in candidates {
        let candidate = PathBuf::from(candidate);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("sshd");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(candidates[0])
}

/// Private loopback OpenSSH server for the live bridge test.
///
/// The test binary re-executes itself with this fixture's `ssh` wrapper first on PATH, so the
/// live connection runs against a server the test owns instead of an SSH server that happens to
/// be installed and configured on the machine. `sshd -i` serves each accepted connection in
/// inetd mode, which needs no privilege separation and no root.
#[cfg(unix)]
struct LoopbackSshd {
    root: PathBuf,
    _dir: TempDir,
    server: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl LoopbackSshd {
    async fn start() -> Self {
        use std::os::fd::OwnedFd;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .prefix("fx-live-ssh")
            .tempdir_in("/tmp")
            .expect("create sshd fixture directory");
        for name in ["host_key", "user_key"] {
            let output = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(dir.path().join(name))
                .output()
                .expect("run ssh-keygen for the sshd fixture");
            assert!(
                output.status.success(),
                "ssh-keygen {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let config = dir.path().join("sshd_config");
        std::fs::write(
            &config,
            format!(
                "HostKey {}\nAuthorizedKeysFile {}\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nLogLevel ERROR\n",
                dir.path().join("host_key").display(),
                dir.path().join("user_key.pub").display(),
            ),
        )
        .expect("write sshd fixture config");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the loopback sshd fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let host_key =
            std::fs::read_to_string(dir.path().join("host_key.pub")).expect("read fixture host key");
        let known_hosts = dir.path().join("known_hosts");
        std::fs::write(&known_hosts, format!("[127.0.0.1]:{port} {host_key}"))
            .expect("write fixture known_hosts");
        let wrapper = dir.path().join("ssh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec /usr/bin/ssh -F /dev/null -o UserKnownHostsFile={} -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=yes -o BatchMode=yes -o UpdateHostKeys=no \"$@\"\n",
                crate::ssh::direct::quote_posix(
                    known_hosts.to_str().expect("UTF-8 known_hosts path")
                )
            ),
        )
        .expect("write the isolated SSH launcher");
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
            .expect("make the SSH launcher executable");
        std::fs::write(dir.path().join("port"), port.to_string()).expect("record fixture port");

        let sshd = sshd_binary();
        assert!(
            sshd.is_file(),
            "Explicit test prerequisite: install an OpenSSH server ({} missing)",
            sshd.display()
        );
        let log = dir.path().join("sshd.log");
        let server = tokio::spawn(async move {
            let mut children = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let stream = stream.into_std().expect("loopback stream");
                        stream.set_nonblocking(false).expect("blocking loopback stream");
                        let input = Stdio::from(OwnedFd::from(stream.try_clone().expect("clone stream")));
                        let output = Stdio::from(OwnedFd::from(stream));
                        let log = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&log)
                            .expect("open sshd fixture log");
                        let mut child = tokio::process::Command::new(&sshd)
                            .args(["-i", "-e", "-f"])
                            .arg(&config)
                            .stdin(input)
                            .stdout(output)
                            .stderr(log)
                            .kill_on_drop(true)
                            .spawn()
                            .expect("spawn sshd -i");
                        children.spawn(async move {
                            let _ = child.wait().await;
                        });
                    }
                    Some(_) = children.join_next(), if !children.is_empty() => {}
                }
            }
        });
        Self {
            root: dir.path().to_path_buf(),
            _dir: dir,
            server,
        }
    }
}

#[cfg(unix)]
impl Drop for LoopbackSshd {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn ssh_bridge_live_loopback_openssh_connection() {
    #[cfg(unix)]
    if let Some(root) = std::env::var_os(LOOPBACK_SSH_FIXTURE) {
        exercise_live_loopback_bridge(Path::new(&root)).await;
        return;
    }

    #[cfg(unix)]
    {
        let sshd = LoopbackSshd::start().await;
        let path = std::env::var_os("PATH").expect("PATH is set");
        let mut paths = vec![sshd.root.clone()];
        paths.extend(std::env::split_paths(&path));
        let output = tokio::time::timeout(
            Duration::from_secs(120),
            tokio::process::Command::new(std::env::current_exe().expect("current test binary"))
                .args([
                    "--exact",
                    "ssh::bridge::tests::ssh_bridge_live_loopback_openssh_connection",
                    "--nocapture",
                ])
                .env(LOOPBACK_SSH_FIXTURE, &sshd.root)
                // The bridge supervises its transport by re-entering this test binary's ignored
                // supervisor entry; without the marker `Owner::prepare` refuses to supervise, and
                // a libtest process never dispatches `run_supervisor_mode` from a main of its own.
                .env("FERRYX_SSH_SUPERVISOR_LIBTEST", "1")
                .env("PATH", std::env::join_paths(paths).expect("join PATH"))
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("bounded child test")
        .expect("run child test");
        let sshd_log = std::fs::read_to_string(sshd.root.join("sshd.log")).unwrap_or_default();
        assert!(
            output.status.success(),
            "child stdout:\n{}\nchild stderr:\n{}\nsshd:\n{sshd_log}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    #[cfg(not(unix))]
    {
        assert!(
            loopback_ssh_available().await,
            "Loopback SSH must be available for live OpenSSH bridge test"
        );
        tokio::time::timeout(
            Duration::from_secs(120),
            exercise_live_loopback_bridge(Path::new("")),
        )
        .await
        .expect("bounded live loopback test");
    }
}

/// The host the live bridge test connects to: the private loopback sshd on Unix, the machine's
/// own loopback SSH elsewhere.
fn live_loopback_host(fixture: &TestFixture, root: &Path) -> SshHost {
    #[cfg(unix)]
    {
        let port: u16 = std::fs::read_to_string(root.join("port"))
            .expect("fixture sshd port")
            .trim()
            .parse()
            .expect("fixture sshd port");
        let user = std::process::Command::new("id")
            .arg("-un")
            .output()
            .expect("run id -un");
        assert!(user.status.success(), "id -un must report the fixture user");
        SshHost {
            os: None,
            id: fixture.host_id.clone(),
            label: "test-host".to_string(),
            hostname: "127.0.0.1".to_string(),
            username: Some(
                String::from_utf8(user.stdout)
                    .expect("user name")
                    .trim()
                    .to_string(),
            ),
            port: Some(port),
            identity_file: Some(root.join("user_key").to_string_lossy().into_owned()),
            jump_host: None,
            source: SshHostSource::Manual,
            auth_method: SshAuthMethod::Key,
            disabled: None,
            shell: None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        sample_host(&fixture.host_id)
    }
}

/// The child half of the live loopback SSH test: connects the bridge client over real OpenSSH.
async fn exercise_live_loopback_bridge(root: &Path) {
    // Use owned daemon fixture; ensure_started preserves the already-live owned daemon,
    // avoiding detached process spawning or unowned daemon lifetimes.
    let fixture = TestFixture::new("live-loopback");
    let host = live_loopback_host(&fixture, root);
    #[cfg(unix)]
    let env = sample_env();
    #[cfg(not(unix))]
    let env = crate::ssh::runtime::detect(&host)
        .await
        .expect("detect live loopback environment");
    #[cfg(windows)]
    let normalize_path = |p: &Path| -> String {
        let canonical = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let s = canonical.to_string_lossy();
        let stripped = s.strip_prefix(r#"\\?\"#).unwrap_or(&s);
        stripped.replace('\\', "/")
    };
    #[cfg(not(windows))]
    let normalize_path = |p: &Path| -> String { p.to_str().unwrap().to_string() };

    let location = HelperLocation {
        executable: normalize_path(&fixture.helper_bin),
        root: normalize_path(&fixture.root),
    };

    let endpoint_path = fixture.root.join("endpoint.json");
    let client = match SshBridgeClient::connect(&host, &env, &location).await {
        Ok(c) => c,
        Err(e) => {
            let ep_path = endpoint_path.clone();
            let (exists, content) = tokio::task::spawn_blocking(move || {
                let exists = ep_path.exists();
                let redacted = std::fs::read_to_string(&ep_path).ok().and_then(|raw| {
                    let mut val: serde_json::Value = serde_json::from_str(&raw).ok()?;
                    if let Some(obj) = val.as_object_mut() {
                        if obj.contains_key("token") {
                            obj.insert("token".into(), serde_json::json!("<redacted>"));
                        }
                    }
                    serde_json::to_string(&val).ok()
                });
                (exists, redacted)
            })
            .await
            .expect("read endpoint.json spawn_blocking join");

            let direct_probe = {
                let mut conn = fixture.spawn_bridge_connection();
                let hs_res = tokio::time::timeout(Duration::from_secs(3), conn.handshake()).await;
                let stderr = conn.check_stderr();
                let child_id = conn.child_id();
                let cleanup = tokio::time::timeout(Duration::from_secs(3), conn.close()).await;
                format!("{hs_res:?} [helper_pid={child_id:?}, stderr={stderr:?}, cleanup={cleanup:?}]")
            };

            panic!(
                "connect SshBridgeClient over OpenSSH failed: {e:?}\n  endpoint_exists={exists}\n  endpoint_content={content:?}\n  direct_helper_probe={direct_probe}",
            );
        }
    };

    assert_eq!(client.host_id(), fixture.host_id);
    let handshake = client.handshake_info();
    assert_eq!(handshake.protocol, 1);
    assert!(handshake.capabilities.iter().any(|c| c == "sshHelperV1"));

    // Register project over SSH bridge
    client
        .project_register("proj-ssh", &normalize_path(&fixture.project_dir))
        .await
        .expect("register project over SSH");

    // Spawn PTY over SSH bridge
    let spawn_res = client
        .pty_spawn(&SpawnParams {
            project_id: "proj-ssh".into(),
            worktree: Some(".".into()),
            cols: Some(80),
            rows: Some(24),
            program: None,
            args: None,
            env: None,
            client_request_id: Some("req-ssh-live".into()),
            agent_integration: None,
        })
        .await
        .expect("pty_spawn over SSH");

    let describe = client
        .reattach(&spawn_res.target)
        .await
        .expect("reattach over SSH");
    assert_eq!(describe.pid, spawn_res.pid);

    client
        .pty_stop(&spawn_res.target)
        .await
        .expect("pty_stop over SSH");
    client.close().await.expect("close client");

    // Dropping fixture reaps the owned daemon_child via RAII
}

#[tokio::test]
async fn test_ssh_bridge_dag_inventory_and_poll() {
    let fixture = TestFixture::new("dag");
    let client = fixture.create_client().await;

    assert!(client.supports_dag());

    client
        .project_register("proj-dag", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    let runs_dir = fixture.project_dir.join(".omo/senpi-task/dag/runs");
    std::fs::create_dir_all(&runs_dir).expect("create runs dir");
    let run_file = runs_dir.join("run-test-1.json");
    let mut run_json: Value = serde_json::from_str(include_str!(
        "../dag/testdata/dag_081e597f-0aa8-4a20-a826-4e3d045aacef.json"
    ))
    .expect("valid DAG checkpoint fixture");
    run_json["runId"] = json!("run-dag-ssh-1");
    run_json["status"] = json!("running");
    std::fs::write(&run_file, serde_json::to_string(&run_json).unwrap()).expect("write run file");

    let runs = client
        .dag_inventory("proj-dag")
        .await
        .expect("query dag inventory");
    assert_eq!(runs.len(), 1);
    // The helper streams raw journal text; only the journal parser normalizes
    // optional fields (e.g. amendCount), so the desktop contract is
    // parse_run_checkpoint, never a bare serde decode.
    let snapshot = crate::dag::journal::parse_run_checkpoint(&runs[0].to_string())
        .expect("desktop parses raw helper checkpoint via parse_run_checkpoint");
    assert_eq!(snapshot.status, crate::dag::journal::DagRunStatus::Running);
    assert_eq!(snapshot.run_id, "run-dag-ssh-1");
    assert!(
        serde_json::from_value::<crate::dag::journal::DagRunSnapshot>(runs[0].clone()).is_err(),
        "raw checkpoints are not directly decodable; the parser contract is required"
    );

    let (mtime, new_runs) = client.dag_poll("proj-dag", 0, &[]).await.expect("dag poll");
    assert!(mtime > 0);
    assert_eq!(new_runs.len(), 1);

    let (mtime2, no_runs) = client
        .dag_poll("proj-dag", mtime, &new_runs)
        .await
        .expect("dag poll with known");
    assert_eq!(mtime2, mtime);
    assert!(no_runs.is_empty());

    let original_time = std::fs::metadata(&run_file).unwrap().modified().unwrap();
    run_json["status"] = json!("completed");
    std::fs::write(&run_file, serde_json::to_vec(&run_json).unwrap()).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&run_file)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(original_time))
        .unwrap();
    let (_, changed_runs) = client
        .dag_poll("proj-dag", mtime, &new_runs)
        .await
        .expect("same-timestamp changed checkpoint crosses real bridge");
    assert_eq!(changed_runs.len(), 1);
    let changed = crate::dag::journal::parse_run_checkpoint(&changed_runs[0].to_string())
        .expect("changed checkpoint parses through parse_run_checkpoint");
    assert_eq!(changed.status, crate::dag::journal::DagRunStatus::Completed);

    client.close().await.expect("close client");
}

/// Real child helper process, real SSH-shaped bridge connections: the desktop
/// opens a helper-owned subscription and receives inventory plus asynchronous
/// updates without ever sending a known-run set or driving a poll loop.
#[tokio::test]
async fn ssh_bridge_dag_subscription_streams_inventory_updates_and_cancels() {
    let fixture = TestFixture::new("dag-stream");
    let client = fixture.create_client().await;
    assert!(
        client.supports_dag_stream(),
        "helper must advertise dagSubscribeV1"
    );

    client
        .project_register("proj-stream", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    let runs_dir = fixture.project_dir.join(".omo/senpi-task/dag/runs");
    std::fs::create_dir_all(&runs_dir).expect("create runs dir");
    let run_file = runs_dir.join("run-stream.json");
    let mut run_json: Value = serde_json::from_str(include_str!(
        "../dag/testdata/dag_081e597f-0aa8-4a20-a826-4e3d045aacef.json"
    ))
    .expect("valid DAG checkpoint fixture");
    run_json["runId"] = json!("run-stream-1");
    run_json["status"] = json!("running");
    std::fs::write(&run_file, serde_json::to_vec(&run_json).unwrap()).expect("write checkpoint");

    // 1. Inventory arrives on the subscribe frame itself.
    let (mut subscription, inventory) = client
        .dag_subscribe_on(fixture.spawn_bridge_connection(), "proj-stream")
        .await
        .expect("open dag subscription");
    assert!(inventory.resync, "first frame must be a full inventory");
    assert_eq!(inventory.runs.len(), 1);
    assert!(inventory.dropped.is_empty());
    let hydrated = crate::dag::journal::parse_run_checkpoint(&inventory.runs[0].to_string())
        .expect("stream frames carry raw checkpoints for parse_run_checkpoint");
    assert_eq!(hydrated.run_id, "run-stream-1");
    assert_eq!(hydrated.status, crate::dag::journal::DagRunStatus::Running);

    // 2. A same-mtime content change is delivered asynchronously, with no
    //    knownRuns payload from the desktop.
    let original_time = std::fs::metadata(&run_file).unwrap().modified().unwrap();
    run_json["status"] = json!("completed");
    std::fs::write(&run_file, serde_json::to_vec(&run_json).unwrap()).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&run_file)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(original_time))
        .unwrap();
    assert_eq!(
        std::fs::metadata(&run_file).unwrap().modified().unwrap(),
        original_time,
        "fixture must preserve the original mtime"
    );

    let update = subscription
        .next_frame(Duration::from_secs(5))
        .await
        .expect("same-mtime update crosses the real bridge");
    assert!(!update.resync);
    assert_eq!(update.runs.len(), 1, "expected exactly the changed run");
    assert!(
        update.sequence > inventory.sequence,
        "sequence must advance"
    );
    let changed = crate::dag::journal::parse_run_checkpoint(&update.runs[0].to_string())
        .expect("update frame parses through parse_run_checkpoint");
    assert_eq!(changed.status, crate::dag::journal::DagRunStatus::Completed);

    // 3. An unchanged rewrite is deduplicated by the helper.
    std::fs::write(&run_file, serde_json::to_vec(&run_json).unwrap()).unwrap();
    let idle = subscription
        .next_frame(Duration::from_millis(600))
        .await
        .expect("idle frame");
    assert!(
        idle.runs.is_empty(),
        "byte-identical rewrite must not be redelivered: {idle:?}"
    );
    assert!(!idle.closed);

    // 4. Explicit cancellation releases the subscription and its connection.
    subscription.unsubscribe().await.expect("unsubscribe");

    client.close().await.expect("close client");
}

/// A subscription must never be opened for a project the helper has not
/// registered, even when the caller passes a real remote directory path.
#[tokio::test]
async fn ssh_bridge_dag_subscription_rejects_unregistered_project() {
    let fixture = TestFixture::new("dag-stream-unregistered");
    let client = fixture.create_client().await;

    let err = client
        .dag_subscribe_on(
            fixture.spawn_bridge_connection(),
            fixture.project_dir.to_str().unwrap(),
        )
        .await
        .expect_err("unregistered project must be rejected");
    assert!(
        matches!(err, BridgeError::TargetNotFound),
        "expected NOT_FOUND, got {err:?}"
    );

    client.close().await.expect("close client");
}

/// Dropping the subscription (the cancellation path used while connecting,
/// registering, or waiting) must release the helper-side subscription without
/// touching PTY lifecycle.
#[tokio::test]
async fn ssh_bridge_dag_subscription_drop_releases_helper_and_keeps_pty_alive() {
    let fixture = TestFixture::new("dag-stream-drop");
    let client = fixture.create_client().await;

    client
        .project_register("proj-drop", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");
    std::fs::create_dir_all(fixture.project_dir.join(".omo/senpi-task/dag/runs"))
        .expect("create runs dir");

    let spawn_res = client
        .pty_spawn(&SpawnParams {
            project_id: "proj-drop".into(),
            worktree: Some(".".into()),
            cols: Some(80),
            rows: Some(24),
            program: None,
            args: None,
            env: None,
            client_request_id: Some("req-dag-drop".into()),
            agent_integration: None,
        })
        .await
        .expect("pty_spawn");

    let (subscription, first) = client
        .dag_subscribe_on(fixture.spawn_bridge_connection(), "proj-drop")
        .await
        .expect("open dag subscription");
    let subscription_id = subscription.id().to_string();
    drop(subscription);

    // The helper released the subscription: a later reference is unknown.
    let mut probe = fixture.spawn_bridge_connection();
    let mut released = false;
    for _ in 0..50 {
        match probe
            .request(
                "dag.next",
                json!({ "subscriptionId": subscription_id, "waitMs": 100 }),
                Duration::from_secs(5),
            )
            .await
        {
            Err(BridgeError::TargetNotFound) => {
                released = true;
                break;
            }
            Ok(_) => continue,
            Err(e) => panic!("unexpected probe error: {e:?}"),
        }
    }
    probe.close().await.expect("close probe");
    assert!(
        released,
        "dropping the subscription must release it on the helper (id {subscription_id}, first seq {})",
        first.sequence
    );

    // The PTY is untouched by DAG subscription teardown.
    let describe = client
        .reattach(&spawn_res.target)
        .await
        .expect("PTY survives DAG subscription teardown");
    assert_eq!(describe.pid, spawn_res.pid);
    assert!(!describe.exited, "DAG teardown must not kill the PTY");

    client.pty_stop(&spawn_res.target).await.expect("pty_stop");
    client.close().await.expect("close client");
}

/// Frame-ordering contract at the desktop parser seam: contiguous frames are
/// accepted, duplicates and regressions are rejected, and a forward gap is only
/// legal when the frame re-establishes the current inventory (`resync`).
#[tokio::test]
async fn ssh_bridge_dag_frame_ordering_requires_contiguity_or_resync() {
    let fixture = TestFixture::new("dag-stream-order");
    let client = fixture.create_client().await;
    client
        .project_register("proj-order", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");
    std::fs::create_dir_all(fixture.project_dir.join(".omo/senpi-task/dag/runs"))
        .expect("create runs dir");

    let (mut subscription, first) = client
        .dag_subscribe_on(fixture.spawn_bridge_connection(), "proj-order")
        .await
        .expect("open dag subscription");
    let id = subscription.id().to_string();
    let base = first.sequence;

    let frame = |sequence: u64, resync: bool| DagFrame {
        subscription_id: id.clone(),
        sequence,
        runs: Vec::new(),
        dropped: Vec::new(),
        resync,
        more: false,
        closed: false,
    };

    // Contiguous: accepted, cursor advances.
    subscription
        .accept_frame_for_test(frame(base + 1, false))
        .expect("contiguous frame is accepted");
    assert_eq!(subscription.last_sequence(), base + 1);

    // Duplicate and regression: rejected, cursor unchanged.
    for stale in [base + 1, base] {
        let err = subscription
            .accept_frame_for_test(frame(stale, false))
            .expect_err("stale frame must be rejected");
        assert!(
            matches!(&err, BridgeError::Protocol(m) if m.contains("regressed")),
            "expected regression rejection, got {err:?}"
        );
    }
    assert_eq!(subscription.last_sequence(), base + 1);

    // Forward gap without resync: rejected (design 4.5 forbids silently
    // applying frames after a loss).
    let err = subscription
        .accept_frame_for_test(frame(base + 5, false))
        .expect_err("gap without resync must be rejected");
    assert!(
        matches!(&err, BridgeError::Protocol(m) if m.contains("gap")),
        "expected gap rejection, got {err:?}"
    );
    assert_eq!(subscription.last_sequence(), base + 1);

    // Same gap carrying a resync inventory: accepted.
    subscription
        .accept_frame_for_test(frame(base + 5, true))
        .expect("resync frame may close a gap");
    assert_eq!(subscription.last_sequence(), base + 5);

    // A frame for a different subscription is never accepted.
    let mut foreign = frame(base + 6, false);
    foreign.subscription_id = format!("{id}-other");
    let err = subscription
        .accept_frame_for_test(foreign)
        .expect_err("foreign subscription frame must be rejected");
    assert!(
        matches!(&err, BridgeError::Protocol(m) if m.contains("foreign subscription")),
        "expected foreign-subscription rejection, got {err:?}"
    );

    subscription.unsubscribe().await.expect("unsubscribe");
    client.close().await.expect("close client");
}

#[tokio::test]
async fn ssh_bridge_dag_subscription_accepts_closed_frame_with_same_sequence() {
    let fixture = TestFixture::new("dag-stream-closed");
    let client = fixture.create_client().await;
    client
        .project_register("proj-closed", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");
    std::fs::create_dir_all(fixture.project_dir.join(".omo/senpi-task/dag/runs"))
        .expect("create runs dir");

    let (mut subscription, first) = client
        .dag_subscribe_on(fixture.spawn_bridge_connection(), "proj-closed")
        .await
        .expect("open dag subscription");
    let id = subscription.id().to_string();
    let current_seq = first.sequence;

    // Terminal closed frame sent by remote helper preserves sequence without incrementing.
    let closed_frame = DagFrame {
        subscription_id: id.clone(),
        sequence: current_seq,
        runs: Vec::new(),
        dropped: Vec::new(),
        resync: false,
        more: false,
        closed: true,
    };

    let accepted = subscription
        .accept_frame_for_test(closed_frame)
        .expect("terminal closed frame with same sequence must be accepted");
    assert!(accepted.closed);
    assert_eq!(accepted.sequence, current_seq);
    assert!(subscription.is_closed());

    subscription.unsubscribe().await.expect("unsubscribe");
    client.close().await.expect("close client");
}

/// A consumer that dies while parked inside a blocking `dag.next` must still be
/// cleaned up. The helper observes EOF only when the blocked call returns, so
/// release is bounded by the requested wait, not unbounded.
#[tokio::test]
async fn ssh_bridge_dag_subscription_released_after_eof_during_blocked_next() {
    let fixture = TestFixture::new("dag-stream-eof");
    let client = fixture.create_client().await;

    client
        .project_register("proj-eof", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");
    std::fs::create_dir_all(fixture.project_dir.join(".omo/senpi-task/dag/runs"))
        .expect("create runs dir");

    let (mut subscription, _first) = client
        .dag_subscribe_on(fixture.spawn_bridge_connection(), "proj-eof")
        .await
        .expect("open dag subscription");
    let subscription_id = subscription.id().to_string();

    // Park a real blocking dag.next on the helper, then kill the consumer.
    let (parked_tx, parked_rx) = tokio::sync::oneshot::channel::<()>();
    let waiter = tokio::spawn(async move {
        let _ = parked_tx.send(());
        let _ = subscription.next_frame(Duration::from_secs(2)).await;
        subscription
    });
    parked_rx.await.expect("waiter started");
    waiter.abort();
    let _ = waiter.await;

    let mut probe = fixture.spawn_bridge_connection();
    let mut released = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        match probe
            .request(
                "dag.next",
                json!({ "subscriptionId": subscription_id, "waitMs": 200 }),
                Duration::from_secs(10),
            )
            .await
        {
            Err(BridgeError::TargetNotFound) => {
                released = true;
                break;
            }
            Ok(_) => continue,
            Err(e) => panic!("unexpected probe error: {e:?}"),
        }
    }
    probe.close().await.expect("close probe");
    assert!(
        released,
        "helper must release subscription {subscription_id} after consumer EOF"
    );

    client.close().await.expect("close client");
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_real_pty_large_session_writes_do_not_block_other_session() {
    let fixture = TestFixture::new("backpressure-iso");
    let client = fixture.create_client().await;
    client
        .project_register("proj-iso", fixture.project_dir.to_str().unwrap())
        .await
        .expect("register project");

    let program = Some("/bin/cat".to_string());
    async fn spawn_one(
        client: &SshBridgeClient,
        program: &Option<String>,
        rid: &'static str,
    ) -> SpawnResult {
        client
            .pty_spawn(&SpawnParams {
                project_id: "proj-iso".into(),
                worktree: Some(".".into()),
                cols: Some(80),
                rows: Some(24),
                program: program.clone(),
                args: Some(vec![]),
                env: None,
                client_request_id: Some(rid.into()),
                agent_integration: None,
            })
            .await
            .expect("pty_spawn")
    }
    let session_a = spawn_one(&client, &program, "req-iso-a").await;
    let session_b = spawn_one(&client, &program, "req-iso-b").await;

    let mut conn_a = fixture.spawn_bridge_connection();
    let _ = conn_a.handshake().await.expect("handshake a");
    let mut conn_b = fixture.spawn_bridge_connection();
    let _ = conn_b.handshake().await.expect("handshake b");

    // Queue a burst of large line-terminated writes on session A's own connection
    // (no reader drains A yet). The claim under test is cross-session non-blockage:
    // session B's write and stream must complete while A's burst is being serviced.
    // The burst handle is awaited before close so no write outlives the test body.
    let (first_write_in_flight, first_write_in_flight_rx) = tokio::sync::oneshot::channel();
    let saturate = {
        let target = session_a.target.clone();
        tokio::spawn(async move {
            let mut first = vec![b'x'; 3900];
            first.extend_from_slice(b"-L0\n");
            let first_ok = conn_a.pty_write(&target, &first).await.is_ok();
            let _ = first_write_in_flight.send(first_ok);
            for k in 1..8 {
                let mut chunk = vec![b'x'; 3900];
                chunk.extend_from_slice(format!("-L{k}\n").as_bytes());
                if conn_a.pty_write(&target, &chunk).await.is_err() {
                    break;
                }
            }
            conn_a
        })
    };
    // Deterministic contention: session A's first large write must actually be in
    // flight (or have failed) before session B proceeds, so the cross-session
    // claim below can no longer pass by scheduling luck.
    let first_ok = first_write_in_flight_rx.await.unwrap_or(false);
    assert!(first_ok, "session A's first large write must succeed");

    // Session B must stay fully interactive while A's burst is in flight or queued.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    conn_b
        .pty_write(&session_b.target, b"b-ping\n")
        .await
        .expect("write b while a burst is in flight");
    let mut transcript_b: Vec<u8> = Vec::new();
    let mut cursor_b = RemoteCursor(0);
    while tokio::time::Instant::now() < deadline {
        if transcript_b.windows(6).any(|w| w == b"b-ping") {
            break;
        }
        let read = conn_b
            .pty_read(&session_b.target, cursor_b, 400)
            .await
            .expect("read b while a burst is in flight");
        cursor_b = read.cursor;
        transcript_b.extend(read.decoded_bytes());
    }
    assert!(
        transcript_b.windows(6).any(|w| w == b"b-ping"),
        "session B output must stream while session A services large writes"
    );

    // Join the burst task before closing so every A write is settled.
    let _conn_a = saturate.await.expect("burst task");

    client.close().await.expect("close client");
}

/// Spawns a `cat` child with piped stdio.
#[cfg(unix)]
fn spawn_cat_child() -> tokio::process::Child {
    tokio::process::Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cat child")
}

/// Spawns a `cat` child plus a duplicate of its stdout pipe handle.
///
/// The duplicate is the test's independent EOF barrier: it reaches end-of-file only when the
/// child (the sole writer of that pipe) is gone.
#[cfg(unix)]
fn spawn_pipe_guarded_cat() -> (tokio::process::Child, std::os::unix::io::RawFd) {
    let child = spawn_cat_child();
    use std::os::unix::io::AsRawFd;
    let stdout = child.stdout.as_ref().expect("child stdout");
    let duped = dup_fd(stdout.as_raw_fd()).expect("dup stdout fd");
    (child, duped)
}

/// Spawns a child that does not exit when its stdin closes, plus a duplicate of its stdout
/// pipe handle and a probe that proves the child is alive.
///
/// `cat` cannot be used where stdin EOF must be ruled out: it exits by itself once the
/// transferred stdin pipe closes, which would make "still alive" assertions vacuous.
///
/// The child is a shell that answers SIGUSR1 on its own probe pipe (fd 3). Its sleeps run
/// with stdio and fd 3 closed, so only the shell holds the stdout and probe pipes: once it is
/// gone both reach EOF. The function returns only after the shell has installed its trap,
/// because an untrapped SIGUSR1 would terminate it. The loop is bounded so that a test that
/// fails before its cleanup cannot leave the shell running for good.
#[cfg(unix)]
fn spawn_pipe_guarded_sleeper() -> (
    tokio::process::Child,
    std::os::unix::io::RawFd,
    LivenessProbe,
) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let (read, write) = cloexec_pipe();
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(
            "trap 'echo alive >&3' USR1; echo ready >&3; \
             n=0; while [ \"$n\" -lt 300 ]; do n=$((n + 1)); \
             sleep 1 </dev/null >/dev/null 2>&1 3>&- & wait $!; done",
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the hook runs between fork and exec and calls only async-signal-safe functions.
    // It hands the probe's write end to the child as fd 3 without close-on-exec.
    unsafe {
        command.pre_exec(move || {
            let installed = if write == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(write, 3)
            };
            if installed < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let child = command.spawn().expect("spawn sleeper child");
    // SAFETY: the child holds its own copy; this one is no longer used.
    unsafe { libc::close(write) };
    // SAFETY: `read` is an open descriptor owned by nothing else.
    let replies = unsafe { OwnedFd::from_raw_fd(read) };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    assert_eq!(
        read_probe_reply(replies.as_raw_fd(), deadline).as_deref(),
        Some(&b"ready\n"[..]),
        "sleeper must announce its trap"
    );
    let stdout = child.stdout.as_ref().expect("child stdout");
    let duped = dup_fd(stdout.as_raw_fd()).expect("dup stdout fd");
    let probe = LivenessProbe {
        pid: child.id().expect("child id"),
        replies,
    };
    (child, duped, probe)
}

/// A pipe whose two ends are close-on-exec from the start where the platform allows it, so a
/// child that another test forks meanwhile cannot inherit the probe's write end.
#[cfg(unix)]
fn cloexec_pipe() -> (std::os::unix::io::RawFd, std::os::unix::io::RawFd) {
    let mut fds = [0; 2];
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: `pipe2` writes two new descriptors into `fds`.
    let created = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    // macOS has no `pipe2`; std itself sets close-on-exec right after `pipe` there.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let created = {
        // SAFETY: `pipe` writes two new descriptors into `fds`, which are owned here.
        let created = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if created == 0 {
            // SAFETY: both descriptors were just created and are owned here.
            unsafe {
                libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        created
    };
    assert_eq!(created, 0, "create probe pipe");
    (fds[0], fds[1])
}

/// Reads one probe message, or `None` at EOF, on error, or once `deadline` passes.
///
/// Interrupted calls are retried. Every message is a single `echo` of a few bytes, which a
/// pipe delivers whole, so one read returns exactly one message.
#[cfg(unix)]
fn read_probe_reply(fd: std::os::unix::io::RawFd, deadline: std::time::Instant) -> Option<Vec<u8>> {
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let timeout_ms = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            return None;
        }
        let mut buf = [0u8; 64];
        // SAFETY: `buf` is live and `fd` is readable (data or EOF).
        let read = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if read < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        return (read > 0).then(|| buf[..read as usize].to_vec());
    }
}

/// Positive proof that a sleeper from [`spawn_pipe_guarded_sleeper`] is running.
#[cfg(unix)]
struct LivenessProbe {
    pid: u32,
    replies: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl LivenessProbe {
    /// Asks the child to answer and waits for the answer.
    ///
    /// Only a running shell executes its trap, so an answer proves the child is alive now. A
    /// child that was killed - even one still dying and not yet a zombie - never answers, and
    /// its probe pipe reaches EOF once it is gone, so a regression that kills it too early
    /// fails here instead of passing as "not exited yet".
    ///
    /// The probe pipe must be quiet before signalling: a child that is already gone has closed
    /// it (EOF reads as readable), and its pid may belong to another process by now, so it is
    /// never signalled; a leftover reply would be just as wrong. The blocking wait is bounded,
    /// runs off the async worker, and reads its own duplicate of the pipe, so dropping this
    /// future mid-wait never leaves a thread reading a descriptor number that was reused.
    async fn answers(&self) -> bool {
        use std::os::fd::AsRawFd;
        let fd = self.replies.as_raw_fd();
        if probe_readable(fd) {
            return false;
        }
        let waiter = self.replies.try_clone().expect("duplicate probe pipe");
        // SAFETY: plain signal to the test's own child, whose probe pipe is still open.
        if unsafe { libc::kill(self.pid as i32, libc::SIGUSR1) } != 0 {
            return false;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let reply =
            tokio::task::spawn_blocking(move || read_probe_reply(waiter.as_raw_fd(), deadline))
                .await
                .expect("probe wait");
        reply.as_deref() == Some(&b"alive\n"[..])
    }
}

/// True when the probe pipe holds a reply or its writer is gone, without reading it.
#[cfg(unix)]
fn probe_readable(fd: std::os::unix::io::RawFd) -> bool {
    loop {
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, zero timeout.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return ready != 0;
    }
}

/// Spawns a `sleep` child with a non-piped stdin, i.e. one `from_child` must reject.
#[cfg(unix)]
fn spawn_stdinless_sleeper() -> (tokio::process::Child, std::os::unix::io::RawFd) {
    let child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("exec sleep 300")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stdin-less sleeper child");
    use std::os::unix::io::AsRawFd;
    let stdout = child.stdout.as_ref().expect("child stdout");
    let duped = dup_fd(stdout.as_raw_fd()).expect("dup stdout fd");
    (child, duped)
}

/// Event barrier: bounded wait for the duplicated child-stdout pipe to reach EOF.
///
/// The duplicate shares the pipe's open file description with the descriptor tokio made
/// non-blocking for the child, so a read returns `WouldBlock` until the writer is gone and a
/// single read samples a race instead of waiting for the event. `poll` reports the hang-up
/// transition itself, and the descriptor is closed on the way out.
#[cfg(unix)]
async fn wait_for_fd_eof(fd: std::os::unix::io::RawFd, timeout_dur: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout_dur;
    let reached = loop {
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
        if ready > 0 {
            let mut byte = [0u8; 1];
            let read = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
            if read == 0 {
                break true;
            }
            if read < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::WouldBlock
                    && error.kind() != std::io::ErrorKind::Interrupted
                {
                    break false;
                }
            }
        } else if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                break false;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    unsafe { libc::close(fd) };
    reached
}

/// Bounded observational wait for a test child's reaping.
///
/// Reaping is not observable through any event API, so this polls `waitpid(WNOHANG)` - which
/// also reaps the process when the runtime's orphan reaper has not already done so - and gives
/// up at the deadline. Callers always establish the pipe-EOF barrier first.
#[cfg(unix)]
async fn wait_for_child_reaped(pid: u32) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let mut status = 0;
        let res = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
        // Reaped now, or already reaped by the runtime's orphan reaper.
        if res == pid as i32
            || (res == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_child_exit_on_drop_with_event_barrier() {
    let (child, stdout_fd) = spawn_pipe_guarded_cat();
    let pid = child.id().expect("child id");
    let conn = BridgeConnection::from_child(child).expect("from_child");
    assert_eq!(conn.child_id(), Some(pid));

    // Drop connection without calling close
    drop(conn);

    // Event barrier: stdout pipe must reach EOF as child is killed on drop
    let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
    assert!(eof, "child process must terminate and close pipe on drop");
    let reaped = wait_for_child_reaped(pid).await;
    assert!(reaped, "child PID {pid} must be reaped after drop");
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_child_exit_on_close_with_event_barrier() {
    let (child, stdout_fd) = spawn_pipe_guarded_cat();
    let pid = child.id().expect("child id");
    let mut conn = BridgeConnection::from_child(child).expect("from_child");

    conn.close().await.expect("close connection");

    // Event barrier: stdout pipe must reach EOF
    let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
    assert!(eof, "child process must terminate and close pipe on close");
    let reaped = wait_for_child_reaped(pid).await;
    assert!(reaped, "child PID {pid} must be reaped after close");
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_child_exit_on_cancellation_with_event_barrier() {
    let (child, stdout_fd) = spawn_pipe_guarded_cat();
    let pid = child.id().expect("child id");
    let mut conn = BridgeConnection::from_child(child).expect("from_child");

    // Begin `close()` and cancel it by dropping the future after one poll. Whether that poll
    // parks (the guard still owns the child) or completes, cancellation must never strand a
    // live child: the guard kills it on drop either way.
    {
        let mut close_fut = Box::pin(conn.close());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let _ = std::future::Future::poll(close_fut.as_mut(), &mut cx);
    }
    drop(conn);

    // Event barrier: the child must terminate and close its stdout pipe
    let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
    assert!(
        eof,
        "child process must terminate on cancelled close and drop"
    );
    let reaped = wait_for_child_reaped(pid).await;
    assert!(
        reaped,
        "child PID {pid} must be reaped after cancelled close"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_imported_connection_has_no_kill_rights() {
    let (child, stdout_fd, probe) = spawn_pipe_guarded_sleeper();
    let pid = child.id().expect("child id");
    let mut conn = BridgeConnection::from_child(child).expect("from_child");

    conn.pause_for_transfer().await.expect("pause_for_transfer");
    let state = conn.export_transfer_state().expect("export_transfer_state");

    // Detach predecessor
    conn.detach_without_kill();
    drop(conn);

    // Detaching releases the handle without signalling the child.
    assert!(
        probe.answers().await,
        "child must survive predecessor detach"
    );

    // The successor keeps the recorded identity but gains no kill rights over a child it does
    // not own: a transferred pid is never a signal target. The sleeper ignores stdin, so this
    // isolates kill rights from a stdin-EOF exit.
    let mut imported = BridgeConnection::from_transfer_state(state).expect("from_transfer_state");
    assert_eq!(imported.child_id(), Some(pid));
    imported.close().await.expect("close imported");
    assert!(
        probe.answers().await,
        "imported close must not kill a child owned by another process"
    );

    // Cleanup: this test spawned the child, so it ends and reaps it explicitly.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
    assert!(
        eof,
        "spawner cleanup must end the child and close its stdout pipe"
    );
    let reaped = wait_for_child_reaped(pid).await;
    assert!(reaped, "test must reap the child it killed");
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_ownership_ordering_detach_rollback_commit() {
    // Part 1: Rollback ordering - pause then rollback retains ownership in predecessor
    {
        let (child, stdout_fd) = spawn_pipe_guarded_cat();
        let pid = child.id().expect("child id");
        let mut conn = BridgeConnection::from_child(child).expect("from_child");

        conn.pause_for_transfer().await.expect("pause");
        conn.unpause_after_rollback();

        // Predecessor dropped after rollback -> must kill child
        drop(conn);
        let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
        assert!(eof, "rollback must retain ownership so drop kills child");
        let reaped = wait_for_child_reaped(pid).await;
        assert!(reaped, "child PID {pid} reaped after rollback drop");
    }

    // Part 2: Commit ordering - detach releases the local handle without killing it, and the
    // successor can never kill a child it does not own.
    {
        let (child, stdout_fd, probe) = spawn_pipe_guarded_sleeper();
        let pid = child.id().expect("child id");
        let mut conn = BridgeConnection::from_child(child).expect("from_child");

        conn.pause_for_transfer().await.expect("pause");
        let state = conn.export_transfer_state().expect("export");
        conn.detach_without_kill();

        // Predecessor is dropped (simulating predecessor process/connection death)
        drop(conn);

        // Barrier check: child MUST NOT be killed by predecessor death!
        assert!(
            probe.answers().await,
            "predecessor death must not kill detached child"
        );

        // Successor imports the transferred pipes and drops: it holds no kill rights.
        let successor = BridgeConnection::from_transfer_state(state).expect("import");
        assert_eq!(successor.child_id(), Some(pid));
        drop(successor);
        assert!(
            probe.answers().await,
            "successor drop must not kill a child it does not own"
        );

        // Cleanup: this test spawned the child, so it ends and reaps it explicitly.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
        assert!(
            eof,
            "spawner cleanup must end the child and close its stdout pipe"
        );
        let reaped = wait_for_child_reaped(pid).await;
        assert!(reaped, "test must reap the child it killed");
    }
}

#[test]
fn ssh_bridge_agent_state_snapshot_dto_and_read_result_contract() {
    let snapshot = AgentStateSnapshot {
        revision: RemoteCursor(42),
        state: "busy".to_string(),
        agent: Some("agent-alpha".to_string()),
        provider_session: Some(json!({ "providerId": "anthropic", "tokens": 120 })),
        detail: Some("processing task".to_string()),
    };

    // Verify camelCase serialization
    let json_val = serde_json::to_value(&snapshot).expect("serialize snapshot");
    assert_eq!(json_val["revision"], "42");
    assert_eq!(json_val["state"], "busy");
    assert_eq!(json_val["agent"], "agent-alpha");
    assert_eq!(json_val["providerSession"]["providerId"], "anthropic");
    assert_eq!(json_val["detail"], "processing task");

    // Verify deserialization
    let decoded: AgentStateSnapshot =
        serde_json::from_value(json_val).expect("deserialize snapshot");
    assert_eq!(decoded, snapshot);

    // ReadResult constructor with agent_state = None (testing default)
    let mut rr_default = ReadResult {
        target: TargetRef {
            host_id: "h1".into(),
            owner_id: "o1".into(),
            epoch: Epoch(1),
            backend_session_id: "s1".into(),
        },
        pid: RemotePid(100),
        cwd: PathBuf::from("/cwd"),
        cursor: RemoteCursor(1),
        after_sequence: 0,
        gap: false,
        exited: false,
        chunks: vec![],
        agent_state: None,
    };
    assert_eq!(rr_default.agent_state, None);

    // ReadResult constructor with agent_state = Some(...)
    rr_default.agent_state = Some(snapshot.clone());
    assert_eq!(rr_default.agent_state, Some(snapshot));

    // Deserializing ReadResult without agentState defaults to None
    let raw_rr_json = json!({
        "target": { "hostId": "h1", "ownerId": "o1", "epoch": "1", "backendSessionId": "s1" },
        "pid": 100,
        "cwd": "/cwd",
        "cursor": "1",
        "afterSequence": 0,
        "gap": false,
        "exited": false,
        "chunks": []
    });
    let parsed_rr: ReadResult =
        serde_json::from_value(raw_rr_json).expect("deserialize without agentState");
    assert_eq!(parsed_rr.agent_state, None);
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_pty_read_with_agent_state_capability_gating() {
    // Connection without agentStateV1 capability
    let ctrl1 = BridgeConnection::from_child(spawn_cat_child()).unwrap();
    let rdr1 = BridgeConnection::from_child(spawn_cat_child()).unwrap();

    let handshake_without_cap = HandshakeResult {
        protocol: PROTOCOL_VERSION,
        capabilities: vec!["sshHelperV1".into()],
        host_id: "test-host".into(),
        owner_id: "test-owner".into(),
        epoch: Epoch(1),
        os: "posix".into(),
        arch: "arm64".into(),
    };

    let client_without = SshBridgeClient {
        control: Arc::new(Mutex::new(ctrl1)),
        reader: Arc::new(Mutex::new(rdr1)),
        host_id: "test-host".into(),
        owner_id: "test-owner".into(),
        epoch: Epoch(1),
        handshake: handshake_without_cap,
    };

    // Connection with agentStateV1 capability
    let ctrl2 = BridgeConnection::from_child(spawn_cat_child()).unwrap();
    let rdr2 = BridgeConnection::from_child(spawn_cat_child()).unwrap();

    let handshake_with_cap = HandshakeResult {
        protocol: PROTOCOL_VERSION,
        capabilities: vec!["sshHelperV1".into(), "agentStateV1".into()],
        host_id: "test-host".into(),
        owner_id: "test-owner".into(),
        epoch: Epoch(1),
        os: "posix".into(),
        arch: "arm64".into(),
    };

    let client_with = SshBridgeClient {
        control: Arc::new(Mutex::new(ctrl2)),
        reader: Arc::new(Mutex::new(rdr2)),
        host_id: "test-host".into(),
        owner_id: "test-owner".into(),
        epoch: Epoch(1),
        handshake: handshake_with_cap,
    };

    // The production seam that gates `agentAfterRevision` on `pty.read`.
    assert!(!client_without.supports_agent_state());
    assert!(client_with.supports_agent_state());

    client_without.close().await.expect("close without");
    client_with.close().await.expect("close with");
}

/// Reads a `KEY=<pid>` line printed by the exit-hook helper process.
#[cfg(unix)]
fn parse_reported_pid(stdout: &str, key: &str) -> Option<u32> {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix(key)?.trim().parse().ok())
}

/// Existence probe only: signal 0 delivers nothing, the kernel just reports whether the pid
/// exists. Used to observe processes that are not this process's children.
#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Bounded wait for a non-child process to disappear (killed, then reaped by its reaper).
#[cfg(unix)]
async fn wait_for_process_gone(pid: u32) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// `from_child` takes stdio before the ownership guard exists, so a setup failure must end the
/// child itself: a sleeper stays alive unless something kills it.
#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_setup_failure_ends_the_child() {
    let (child, stdout_fd) = spawn_stdinless_sleeper();
    let pid = child.id().expect("child id");

    let err = match BridgeConnection::from_child(child) {
        Err(err) => err,
        Ok(_) => panic!("from_child must reject a child without piped stdin"),
    };
    assert!(
        matches!(err, BridgeError::ProcessSpawn(_)),
        "expected ProcessSpawn, got {err:?}"
    );

    // Event barrier: the child's stdout pipe must reach EOF because the child is gone.
    let eof = wait_for_fd_eof(stdout_fd, Duration::from_secs(5)).await;
    assert!(
        eof,
        "setup failure must end the child and close its stdout pipe"
    );
    // A dying process closes its descriptors before it turns into a zombie, so at the EOF
    // barrier `waitpid(WNOHANG)` may still report it running. The bounded reap wait proves the
    // exit instead: it succeeds only once the child has exited.
    let reaped = wait_for_child_reaped(pid).await;
    assert!(
        reaped,
        "setup failure must end child PID {pid} and let it be reaped"
    );
}
/// Hosts supervisor mode inside the test binary, whose harness cannot take custom argv.
#[cfg(unix)]
#[test]
#[ignore = "invoked as a subprocess by Owner::prepare through FERRYX_SSH_SUPERVISOR_LIBTEST"]
fn ssh_bridge_transport_supervisor_entry() {
    if let Some(code) = crate::ssh::transport_unix::run_supervisor_mode() {
        std::process::exit(code);
    }
}

#[cfg(unix)]
fn prepare_test_owner(
    command: &mut tokio::process::Command,
    supervisor_program: Option<&std::path::Path>,
) -> crate::ssh::transport_unix::Owner {
    crate::ssh::transport_unix::Owner::prepare_for_test(command, true, supervisor_program)
        .expect("prepare supervised owner")
}

/// Transport fixture that blocks on its stdin and never exits by timer: only an explicit kill, or
/// the stdin EOF that follows its owner's death, can move it.
#[cfg(unix)]
fn blocked_transport_command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("read -r _ <&0; exec sleep 1000000000");
    command
}

/// Spawns a supervised blocked transport and reports both pids.
#[cfg(unix)]
async fn spawn_supervised_transport() -> (BridgeConnection, u32, u32) {
    let mut command = blocked_transport_command();
    let owner = prepare_test_owner(&mut command, None);
    let child = command.spawn().expect("spawn supervisor");
    let supervisor_pid = child.id().expect("supervisor pid");
    let owner = owner.attach(&child).await.expect("attach owner");
    let transport_pid = owner.transport_pid().expect("transport pid");
    let connection =
        BridgeConnection::from_supervised_child(child, owner).expect("supervised connection");
    (connection, supervisor_pid, transport_pid)
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervised_close_ends_transport() {
    let (mut connection, supervisor_pid, transport_pid) = spawn_supervised_transport().await;
    assert!(process_exists(transport_pid), "transport must be running");

    connection
        .close()
        .await
        .expect("close supervised connection");

    assert!(
        wait_for_process_gone(transport_pid).await,
        "closing the lease must end transport {transport_pid}"
    );
    assert!(
        wait_for_process_gone(supervisor_pid).await,
        "supervisor {supervisor_pid} must exit after reaping its transport"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervised_drop_ends_transport() {
    let (connection, supervisor_pid, transport_pid) = spawn_supervised_transport().await;
    assert!(process_exists(transport_pid), "transport must be running");

    drop(connection);

    assert!(
        wait_for_process_gone(transport_pid).await,
        "dropping the owner must end transport {transport_pid}"
    );
    assert!(
        wait_for_process_gone(supervisor_pid).await,
        "supervisor {supervisor_pid} must exit after reaping its transport"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervised_release_keeps_transport_for_this_process() {
    let (mut connection, _supervisor_pid, transport_pid) = spawn_supervised_transport().await;

    connection.detach_without_kill();
    drop(connection);

    assert!(
        process_exists(transport_pid),
        "a released supervised transport must survive its connection while the lease is open"
    );
}

/// The `true` binary: macOS keeps it in `/usr/bin`, Linux distributions in `/bin`, so probe the
/// known locations before falling back to PATH resolution.
#[cfg(unix)]
fn true_binary() -> PathBuf {
    let candidates = ["/usr/bin/true", "/bin/true"];
    for candidate in candidates {
        let candidate = PathBuf::from(candidate);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("true");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(candidates[0])
}

/// A failed supervisor handshake must close the lease and leave nothing running.
#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervision_attach_failure_leaves_no_supervisor() {
    let mut command = blocked_transport_command();
    let owner = prepare_test_owner(&mut command, Some(true_binary().as_path()));
    let mut child = command.spawn().expect("spawn supervisor");
    let supervisor_pid = child.id().expect("supervisor pid");

    let attach = owner.attach(&child).await;
    assert!(
        attach.is_err(),
        "a silent supervisor must fail the handshake"
    );
    drop(attach);

    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("supervisor must exit once the lease is closed")
        .expect("supervisor wait");
    assert!(
        !process_exists(supervisor_pid) || status.code().is_some(),
        "supervisor {supervisor_pid} must be reaped after the failed handshake"
    );
}

/// Owner process for the two owner-death proofs: it holds a supervised blocked transport, reports
/// readiness, then either parks for a `SIGKILL` or leaves through `std::process::exit`.
#[cfg(unix)]
#[test]
#[ignore = "spawned as a subprocess by the owner-death proof tests"]
fn ssh_bridge_transport_owner_scenario() {
    if std::env::var_os("FERRYX_TRANSPORT_OWNER_SCENARIO").is_none() {
        return;
    }
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let (_connection, supervisor_pid, transport_pid) = spawn_supervised_transport().await;
        println!("SUPERVISOR_PID={supervisor_pid}");
        println!("TRANSPORT_PID={transport_pid}");
        println!("READY");
        if std::env::var_os("FERRYX_TRANSPORT_OWNER_EXIT").is_some() {
            std::process::exit(0);
        }
        std::future::pending::<()>().await;
    });
}

/// Spawns the owner scenario and waits for its readiness report, keeping its stdout readable as
/// the death barrier: the supervisor inherits that pipe, so it reaches EOF only once the owner is
/// gone *and* the supervisor has finished killing and reaping the transport.
#[cfg(unix)]
async fn spawn_owner_scenario(
    exit_cleanly: bool,
) -> (
    tokio::process::Child,
    tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    u32,
) {
    use tokio::io::AsyncBufReadExt;

    let current_exe = std::env::current_exe().expect("current test binary");
    let mut command = tokio::process::Command::new(current_exe);
    command
        .args([
            "--ignored",
            "--nocapture",
            "ssh_bridge_transport_owner_scenario",
        ])
        .env("FERRYX_TRANSPORT_OWNER_SCENARIO", "1")
        .stdout(Stdio::piped());
    if exit_cleanly {
        command.env("FERRYX_TRANSPORT_OWNER_EXIT", "1");
    }
    let mut scenario = command.spawn().expect("spawn owner scenario");
    let stdout = scenario.stdout.take().expect("scenario stdout");
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut transport_pid = None;
    loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("owner scenario did not report readiness in time")
            .expect("owner scenario stdout")
            .expect("owner scenario exited before reporting readiness");
        if line.trim() == "READY" {
            break;
        }
        if let Some(pid) = parse_reported_pid(&line, "TRANSPORT_PID=") {
            transport_pid = Some(pid);
        }
    }
    let transport_pid = transport_pid.expect("owner scenario transport pid");
    (scenario, lines, transport_pid)
}

#[cfg(unix)]
async fn assert_scenario_stdout_closed(
    lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut diagnostics: Vec<String> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, lines.next_line()).await {
            Ok(Ok(None)) => return,
            Ok(Ok(Some(line))) => diagnostics.push(line),
            Ok(Err(error)) => {
                panic!("scenario stdout failed: {error}; lines seen: {diagnostics:?}")
            }
            Err(_) => panic!(
                "scenario stdout did not reach EOF before the deadline; lines seen: {diagnostics:?}"
            ),
        }
    }
}

/// `SIGKILL` of the owning process must end the supervised transport, not strand it.
#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_owner_sigkill_ends_supervised_transport() {
    let (mut scenario, mut lines, transport_pid) = spawn_owner_scenario(false).await;

    scenario.kill().await.expect("SIGKILL the owner scenario");
    let _ = scenario.wait().await;

    assert_scenario_stdout_closed(&mut lines).await;
    assert!(
        !process_exists(transport_pid),
        "owner SIGKILL must end transport {transport_pid}"
    );
}

/// `std::process::exit` of the owning process must end the supervised transport as well.
#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_owner_process_exit_ends_supervised_transport() {
    let (mut scenario, mut lines, transport_pid) = spawn_owner_scenario(true).await;

    let status = tokio::time::timeout(Duration::from_secs(10), scenario.wait())
        .await
        .expect("owner scenario did not exit in time")
        .expect("owner scenario wait");
    assert!(
        status.success(),
        "owner scenario must exit cleanly: {status}"
    );

    assert_scenario_stdout_closed(&mut lines).await;
    assert!(
        !process_exists(transport_pid),
        "owner process exit must end transport {transport_pid}"
    );
}

/// The supervised stdio wiring must carry the transport's own bytes: writing through the
/// connection reaches the transport stdin and its stdout returns intact, with the supervisor's own
/// stdio (a libtest harness here) kept out of the protocol.
#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervised_stdio_direction_round_trip() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut command = tokio::process::Command::new("/bin/cat");
    let owner = prepare_test_owner(&mut command, None);
    let child = command.spawn().expect("spawn supervisor");
    let owner = owner.attach(&child).await.expect("attach owner");
    let mut connection =
        BridgeConnection::from_supervised_child(child, owner).expect("supervised connection");

    let writer = connection.writer.as_mut().expect("connection writer");
    writer
        .write_all(b"supervised-stdio\n")
        .await
        .expect("write to transport stdin");
    writer.flush().await.expect("flush transport stdin");

    let reader = connection.reader.as_mut().expect("connection reader");
    let mut chunk = [0u8; 17];
    tokio::time::timeout(Duration::from_secs(10), reader.read_exact(&mut chunk))
        .await
        .expect("supervised stdio round trip timed out")
        .expect("read transport stdout");
    assert_eq!(&chunk, b"supervised-stdio\n");
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervised_mux_preserves_exit_code_127() {
    let pool = std::sync::Arc::new(crate::ssh::transport_unix_mux::MuxSupervisorPool::new(
        true,
        None,
        Some(300),
    ));
    let args = vec![
        "-c".to_string(),
        "printf 'ferryx-ssh-helper: not found\\n' >&2; exit 127".to_string(),
    ];
    let handle = tokio::task::spawn_blocking(move || {
        pool.spawn_transport("/bin/sh", &args, &[], None)
    })
    .await
    .expect("spawn_blocking mux")
    .expect("mux spawn_transport");
    let owner = crate::ssh::transport_unix::Owner::from_mux(handle).expect("owner from mux");
    let mut connection =
        BridgeConnection::from_supervised_mux(owner).expect("connection from supervised mux");

    let result = connection
        .request("ping", serde_json::json!({}), Duration::from_secs(5))
        .await;
    let _ = connection.close().await;

    match result {
        Err(BridgeError::ProcessExited { code, stderr }) => {
            assert_eq!(code, Some(127), "mux supervision must preserve exit code 127");
            assert!(
                stderr.contains("not found"),
                "expected stderr from exited helper, got {stderr:?}"
            );
        }
        other => panic!("expected BridgeError::ProcessExited with code 127, got {other:?}"),
    }
}

#[tokio::test]
async fn ssh_bridge_handshake_mismatch_returns_connection_closed() {
    let fixture1 = TestFixture::new("handshake-mismatch-1");
    let fixture2 = TestFixture::new("handshake-mismatch-2");

    let control = fixture1.spawn_bridge_connection();
    let reader = fixture2.spawn_bridge_connection();

    let result = SshBridgeClient::from_connections(control, reader, &fixture1.host_id).await;
    match result {
        Err(BridgeError::ConnectionClosed) => {}
        Err(other) => panic!("expected BridgeError::ConnectionClosed, got {other:?}"),
        Ok(_) => panic!("mismatched connections must fail with ConnectionClosed, got Ok"),
    }
}

/// On stdout EOF, `request()` must await `stderr_task` to completion (stderr EOF) before reading
/// `check_stderr()` and calling `close()`, so trailing stderr written just before exit is not dropped.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn ssh_bridge_request_stdout_eof_awaits_stderr_drain() {
    use std::io::Write;
    use std::os::unix::io::FromRawFd;

    let dir = tempfile::tempdir().expect("create tempdir");
    let fifo_path = dir.path().join("ack.pipe");
    let c_path =
        std::ffi::CString::new(fifo_path.to_str().expect("fifo path string")).expect("cstring");
    // SAFETY: c_path is a valid NUL-terminated path owned throughout the syscall.
    let res = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(res, 0, "mkfifo failed");

    // SAFETY: c_path remains valid; O_RDWR avoids a blocking open rendezvous.
    let fifo_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(fifo_fd >= 0, "open fifo O_RDWR failed");
    // SAFETY: open returned a fresh valid descriptor, transferred exactly once to File.
    let mut fifo_file = unsafe { std::fs::File::from_raw_fd(fifo_fd) };

    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!(
            "exec 1>&-; read -r _ < '{}'; printf 'Permission denied (publickey).\\n' >&2; exit 255",
            fifo_path.display()
        ));
    let owner = prepare_test_owner(&mut command, None);
    let child = command.spawn().expect("spawn supervisor");
    let owner = owner.attach(&child).await.expect("attach owner");
    let mut connection =
        BridgeConnection::from_supervised_child(child, owner).expect("supervised connection");

    let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
    connection.stdout_eof_tx = Some(eof_tx);

    let release_task = tokio::spawn(async move {
        if matches!(tokio::time::timeout(Duration::from_secs(3), eof_rx).await, Ok(Ok(()))) {
            let _ = fifo_file.write_all(b"go\n");
            let _ = fifo_file.flush();
        }
    });

    let result = connection
        .request("ping", serde_json::json!({}), Duration::from_secs(5))
        .await;

    let _ = connection.close().await;
    let _ = release_task.await;

    match result {
        Err(BridgeError::ProcessExited { stderr, .. }) => {
            assert!(
                stderr.contains("Permission denied"),
                "expected stderr to contain 'Permission denied', got: {stderr:?}"
            );
        }
        other => panic!("expected BridgeError::ProcessExited with stderr, got {other:?}"),
    }
}

/// The supervisor must restore `FD_CLOEXEC` on all inherited spec descriptors before spawning the
/// transport child. If `set_cloexec` is omitted, the child inherits duplicate descriptors (such
/// as the raw stdout write end), preventing EOF detection when the child closes its stdio.
#[cfg(unix)]
#[tokio::test]
async fn ssh_bridge_supervisor_spec_descriptors_have_cloexec_restored() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // The transport child waits for a trigger on stdin, then closes stdout (fd 1) and parks on
    // stdin again. If the supervisor failed to restore FD_CLOEXEC on `spec.stdout_fd`, the child
    // retains the unclosed raw stdout descriptor, so `connection.reader` will never reach EOF
    // while the child is alive.
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("read -r _ <&0; exec 1>&-; read -r _ <&0");

    let owner = prepare_test_owner(&mut command, None);
    let child = command.spawn().expect("spawn supervisor");
    let supervisor_pid = child.id().expect("supervisor pid");
    let owner = owner.attach(&child).await.expect("attach owner");
    let transport_pid = owner.transport_pid().expect("transport pid");
    let mut connection =
        BridgeConnection::from_supervised_child(child, owner).expect("supervised connection");

    assert!(process_exists(transport_pid), "transport must be running");
    assert!(process_exists(supervisor_pid), "supervisor must be running");

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let reader = connection.reader.take().expect("connection reader");
    let mut read_handle = tokio::spawn(async move {
        let mut reader = reader;
        let mut buf = [0u8; 1];
        ready_tx.send(()).expect("notify reader subscription");
        let res = reader.read(&mut buf).await;
        (reader, res)
    });

    ready_rx.await.expect("wait for reader subscription");

    let writer = connection.writer.as_mut().expect("connection writer");
    writer
        .write_all(b"close-stdout\n")
        .await
        .expect("write trigger to transport stdin");
    writer.flush().await.expect("flush transport stdin");

    let read_result = tokio::time::timeout(Duration::from_secs(5), &mut read_handle).await;
    connection
        .close()
        .await
        .expect("close supervised connection before asserting EOF");
    if read_result.is_err() {
        read_handle.abort();
        let _ = read_handle.await;
    }
    let (returned_reader, _outcome) = match read_result {
        Ok(Ok((r, Ok(0)))) => (r, ()),
        Ok(Ok((_, Ok(n)))) => panic!("expected EOF on closed stdout, got {n} bytes"),
        Ok(Ok((_, Err(e)))) => panic!("read stdout failed: {e}"),
        Ok(Err(join_err)) => panic!("read task join failed: {join_err}"),
        Err(_) => panic!(
            "stdout EOF timed out while the transport was live; a pipe writer remained open"
        ),
    };
    connection.reader = Some(returned_reader);

    assert!(
        !process_exists(transport_pid),
        "transport {transport_pid} must exit after close"
    );
    assert!(
        !process_exists(supervisor_pid),
        "supervisor {supervisor_pid} must exit after close"
    );
}
