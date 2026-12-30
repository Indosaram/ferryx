use super::*;
use std::path::PathBuf;
use std::process::Stdio;

#[test]
fn ssh_reconnect_safety_setup_error_preserves_structured_fields() {
    // Given: setup failed with a machine-readable code and diagnostic details.
    let expected = IpcError::new(
        ferryx_foundation::ipc_error::IpcErrorCode::IoError,
        "opaque diagnostic",
    )
    .with_details(serde_json::json!({"stage": "transport", "exitCode": 255}));
    // When: the error crosses the bridge boundary.
    let converted = BridgeError::from(expected.clone());
    // Then: the runtime can classify the original fields without parsing prose.
    match converted {
        BridgeError::SshSetup(actual) => assert_eq!(actual, expected),
        other => panic!("Setup error lost its structured fields: {other:?}"),
    }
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
        reader_priority: None,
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
        reader_priority: None,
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
    if let Some(code) = crate::transport_unix::run_supervisor_mode() {
        std::process::exit(code);
    }
}

#[cfg(unix)]
fn prepare_test_owner(
    command: &mut tokio::process::Command,
    supervisor_program: Option<&std::path::Path>,
) -> crate::transport_unix::Owner {
    crate::transport_unix::Owner::prepare_for_test(command, true, supervisor_program)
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
    let pool = std::sync::Arc::new(crate::transport_unix::MuxSupervisorPool::new(
        true,
        None,
        Some(300),
    ));
    let args = vec![
        "-c".to_string(),
        "printf 'ferryx-ssh-helper: not found\\n' >&2; exit 127".to_string(),
    ];
    let handle =
        tokio::task::spawn_blocking(move || pool.spawn_transport("/bin/sh", &args, &[], None))
            .await
            .expect("spawn_blocking mux")
            .expect("mux spawn_transport");
    let owner = crate::transport_unix::Owner::from_mux(handle).expect("owner from mux");
    let mut connection =
        BridgeConnection::from_supervised_mux(owner).expect("connection from supervised mux");

    let result = connection
        .request("ping", serde_json::json!({}), Duration::from_secs(5))
        .await;
    let _ = connection.close().await;

    match result {
        Err(BridgeError::ProcessExited { code, stderr }) => {
            assert_eq!(
                code,
                Some(127),
                "mux supervision must preserve exit code 127"
            );
            assert!(
                stderr.contains("not found"),
                "expected stderr from exited helper, got {stderr:?}"
            );
        }
        other => panic!("expected BridgeError::ProcessExited with code 127, got {other:?}"),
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
    command.arg("-c").arg(format!(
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
        if matches!(
            tokio::time::timeout(Duration::from_secs(3), eof_rx).await,
            Ok(Ok(()))
        ) {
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
        Err(_) => {
            panic!("stdout EOF timed out while the transport was live; a pipe writer remained open")
        }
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

#[tokio::test]
async fn read_frame_async_with_buf_reuses_scratch_and_handles_clean_vs_truncated_eof() {
    let mut wire = Vec::new();
    let msg1 = json!({"ok": true, "seq": 1});
    let msg2 = json!({"ok": true, "seq": 2, "pad": "a".repeat(256)});
    for msg in [&msg1, &msg2] {
        let body = serde_json::to_vec(msg).unwrap();
        wire.extend_from_slice(&(body.len() as u32).to_be_bytes());
        wire.extend_from_slice(&body);
    }

    let mut cursor = std::io::Cursor::new(wire);
    let mut scratch = Vec::new();
    let first = read_frame_async_with_buf(&mut cursor, Duration::from_secs(1), &mut scratch)
        .await
        .unwrap()
        .expect("first frame");
    assert_eq!(first, msg1);
    let second = read_frame_async_with_buf(&mut cursor, Duration::from_secs(1), &mut scratch)
        .await
        .unwrap()
        .expect("second frame");
    assert_eq!(second, msg2);
    // Clean EOF at frame boundary returns Ok(None).
    assert!(
        read_frame_async_with_buf(&mut cursor, Duration::from_secs(1), &mut scratch)
            .await
            .unwrap()
            .is_none()
    );

    // Bad condition: truncated 1..=3 byte length header returns BridgeError::Io(UnexpectedEof).
    for truncated_len in 1..=3usize {
        let mut partial = std::io::Cursor::new(vec![0u8; truncated_len]);
        let err = read_frame_async_with_buf(&mut partial, Duration::from_secs(1), &mut scratch)
            .await
            .unwrap_err();
        assert!(
            matches!(err, BridgeError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof for {truncated_len}-byte truncated header, got {err:?}"
        );
    }
}
