use super::*;
use portable_pty::CommandBuilder;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

// portable-pty hands the program path to the OS verbatim, so the tests must name a shell that
// exists on the host: /bin/sh on unix, ComSpec (cmd.exe) on Windows.
fn test_shell() -> CommandBuilder {
    #[cfg(unix)]
    {
        CommandBuilder::new("/bin/sh")
    }

    #[cfg(not(unix))]
    {
        CommandBuilder::new(
            std::env::var_os("ComSpec").unwrap_or_else(|| std::ffi::OsString::from("cmd.exe")),
        )
    }
}

#[tokio::test]
async fn test_spawn_startup_command_omo() {
    let startup = ferryx_daemon_client::daemon::protocol::TerminalStartup::AgentResume {
        agent_type: "omo".to_string(),
        provider_session: ferryx_daemon_client::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: ferryx_daemon_client::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: "fake-test-session".to_string(),
            transcript_path: None,
        },
        profile: None,
    };
    let cmd = ferryx_terminal::shell::resolve_startup_command(None, Some(&startup))
        .expect("resolve startup command");
    let manager = PtyManager::new();
    let res = manager.spawn(cmd, 80, 24);
    assert!(
        res.is_ok(),
        "spawning omo should succeed without 'not found in PATH' error: {:?}",
        res.err()
    );
    if let Ok((session_id, _)) = res {
        let _ = manager.close_session(&session_id).await;
    }
}

// The `printf done` payload is POSIX; cmd.exe has no equivalent builtin.
#[cfg(unix)]
#[tokio::test]
async fn terminal_service_natural_exit_closes_daemon_owned_output_stream() {
    let pty_manager = Arc::new(PtyManager::new());
    let output_hub = Arc::new(TerminalOutputHub::new(1024));
    let service = TerminalService::new(Arc::clone(&pty_manager), Arc::clone(&output_hub));
    let mut command = test_shell();
    command.arg("-c");
    command.arg("printf done");

    let repo = tempfile::tempdir().expect("tempdir");
    ferryx_worktree::run_git(repo.path(), &["init"]).expect("git init");
    let manager = ferryx_worktree::WorktreeManager::try_new(repo.path()).expect("worktree manager");
    command.cwd(repo.path());
    let (session_id, _legacy_rx) = service
        .spawn_in_worktree(command, 80, 24, &manager, repo.path())
        .expect("spawn service session");
    let attachment = service
        .attach_with_sequence(&session_id, None)
        .expect("attach while session is live");
    let mut receiver = attachment.receiver;

    timeout(Duration::from_secs(5), async {
        while let Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) =
            receiver.recv().await
        {}
    })
    .await
    .expect("natural exit closes output stream");
    assert!(!output_hub.has_session(&session_id));
}

#[tokio::test]
async fn test_terminal_service_sequence_safe_attach_and_replay() {
    let pty_manager = Arc::new(PtyManager::new());
    let output_hub = Arc::new(TerminalOutputHub::new(1024));
    let service = TerminalService::new(Arc::clone(&pty_manager), Arc::clone(&output_hub));

    let (session_id, _rx) = pty_manager.spawn(test_shell(), 80, 24).expect("spawn");
    let _hub_rx = output_hub.register_session(&session_id);

    output_hub.publish(&session_id, b"chunk 1;".to_vec());
    output_hub.publish(&session_id, b"chunk 2;".to_vec());

    // Test non-existent session
    let err = service.attach_with_sequence("invalid-session", None);
    assert!(matches!(err, Err(PtyError::SessionNotFound(_))));

    // Test valid attach full history
    let attach = service
        .attach_with_sequence(&session_id, None)
        .expect("attach successful");
    assert_eq!(attach.snapshot.history_start_sequence, Some(1));
    assert_eq!(attach.snapshot.history_end_sequence, Some(2));
    assert_eq!(attach.snapshot.history, b"chunk 1;chunk 2;");
    assert_eq!(attach.snapshot.gap, None);

    // Test replay after sequence 1
    let attach_partial = service
        .attach_with_sequence(&session_id, Some(1))
        .expect("partial attach");
    assert_eq!(attach_partial.snapshot.history_start_sequence, Some(2));
    assert_eq!(attach_partial.snapshot.history_end_sequence, Some(2));
    assert_eq!(attach_partial.snapshot.history, b"chunk 2;");
    assert_eq!(attach_partial.snapshot.gap, None);

    service.close_session(&session_id).await.expect("close");
    assert!(!service.output_hub().has_session(&session_id));
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn a_wedged_pty_does_not_block_the_async_runtime_thread() {
    let service = TerminalService::default();
    // Raw mode matters: in canonical mode the tty discards input past a full line instead of
    // blocking the writer, so the queue would never report WouldBlock. The marker is printed
    // only after `stty` has applied, so the fill below starts against a raw-mode tty.
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "stty raw -echo; printf 'T3_%s' READY; sleep 30"]);
    let (session_id, mut rx) = service
        .pty_manager()
        .spawn(cmd, 80, 24)
        .expect("spawn sleep child");
    let mut seen = Vec::new();
    timeout(Duration::from_secs(5), async {
        while !String::from_utf8_lossy(&seen).contains("T3_READY") {
            let chunk = rx
                .recv()
                .await
                .expect("child output closed before ready marker");
            seen.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("child must report raw mode within 5s");

    let session = service
        .pty_manager()
        .get_session(&session_id)
        .expect("session exists");
    let pid = session.pid().expect("child pid");

    // Fill the PTY input queue to a real kernel WouldBlock. Linux queues master writes in the
    // pty's flip buffer and a kernel worker later moves them into the slave's line discipline,
    // so a WouldBlock seen before that worker ran is not final: the move frees room and the
    // write under test would be accepted outright. The queue is full for good only once the
    // line discipline itself is full, so wait for that exact state (the slave's FIONREAD) and
    // fill again.
    let master_fd = session.raw_master_fd().expect("raw master fd");
    unsafe {
        let flags = libc::fcntl(master_fd, libc::F_GETFL);
        if flags >= 0 && (flags & libc::O_NONBLOCK) == 0 {
            libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    #[cfg(target_os = "linux")]
    let slave = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(session.slave_tty_name().expect("pty slave path"))
            .expect("open pty slave")
    };
    let fill_chunk = vec![b'x'; 65536];
    let mut accepted = 0usize;
    let settle_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        // Sampled before the fill: once the line discipline is full nothing can move out of
        // the flip buffer afterwards, so the fill's WouldBlock is final.
        #[cfg(target_os = "linux")]
        let discipline_full = {
            use std::os::fd::AsRawFd;
            let mut queued: libc::c_int = 0;
            // SAFETY: `slave` is an open tty fd; FIONREAD writes one c_int.
            assert_eq!(
                unsafe { libc::ioctl(slave.as_raw_fd(), libc::FIONREAD, &mut queued) },
                0
            );
            // A raw-mode n_tty read buffer holds N_TTY_BUF_SIZE - 1 bytes at most.
            queued >= 4095
        };
        // Other kernels hand master writes to the line discipline synchronously.
        #[cfg(not(target_os = "linux"))]
        let discipline_full = true;
        let mut chunk_size = fill_chunk.len();
        loop {
            // SAFETY: `fill_chunk` is live for the call and holds at least `chunk_size` bytes;
            // `master_fd` belongs to the session retained above.
            let n = unsafe { libc::write(master_fd, fill_chunk.as_ptr().cast(), chunk_size) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::WouldBlock {
                    panic!("unexpected error saturating PTY: {err}");
                }
                // Step down so the queue is full to a single byte: WouldBlock on a 64 KiB
                // write does not prove the one-byte write under test cannot fit.
                if chunk_size > 1 {
                    chunk_size = (chunk_size / 2).max(1);
                    continue;
                }
                break;
            }
            if n == 0 {
                panic!("PTY write returned zero while saturating queue");
            }
            accepted += n as usize;
            assert!(accepted < 4 * 1024 * 1024, "exceeded 4 MiB saturation cap");
        }
        if discipline_full {
            break;
        }
        assert!(
            std::time::Instant::now() < settle_deadline,
            "pty line discipline never filled; accepted={accepted}"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // Call write_input_operation - wrap ONLY the synchronous call in Instant timing
    let call_start = std::time::Instant::now();
    let op = service
        .write_input_operation(&session_id, 0, b"x".to_vec())
        .expect("write_input_operation synchronous call succeeds");
    let call_duration = call_start.elapsed();
    assert!(
        call_duration < Duration::from_millis(100),
        "synchronous call must return under 100ms, took {call_duration:?}"
    );

    // Spawn a task to verify the single runtime worker thread is not blocked
    use std::sync::atomic::{AtomicBool, Ordering};
    let ran = Arc::new(AtomicBool::new(false));
    let ran_clone = Arc::clone(&ran);
    tokio::spawn(async move {
        ran_clone.store(true, Ordering::Release);
    });

    // Poll the write future: must remain pending while PTY queue is full
    let timed_out = timeout(Duration::from_millis(200), op).await;
    assert!(
        timed_out.is_err(),
        "write future must remain pending while PTY queue is saturated"
    );
    assert!(
        ran.load(Ordering::Acquire),
        "spawned task must have executed during timeout window (reactor was not blocked)"
    );

    // Clean up: release the slave probe first so the master reader sees EOF at once, then
    // SIGKILL the child pid and close the session.
    #[cfg(target_os = "linux")]
    drop(slave);
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    let _ = service.close_session(&session_id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn local_input_still_reaches_the_child() {
    let service = TerminalService::default();
    let cmd = test_shell();
    let (session_id, mut rx) = service
        .pty_manager()
        .spawn(cmd, 80, 24)
        .expect("spawn shell");

    let op = service
        .write_input_operation(&session_id, 0, b"printf 'T3_%s\\n' 'OK'\n".to_vec())
        .expect("write_input_operation returns op");
    op.await.expect("write future succeeds");

    let mut accumulated = Vec::new();
    let mut found = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(500), rx.recv()).await {
            Ok(Some(chunk)) => {
                accumulated.extend_from_slice(&chunk);
                let text = String::from_utf8_lossy(&accumulated);
                if text.contains("T3_OK") {
                    found = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => continue,
        }
    }

    assert!(
        found,
        "Expected output containing 'T3_OK', got: {}",
        String::from_utf8_lossy(&accumulated)
    );

    let _ = service.close_session(&session_id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_large_local_paste_is_not_rejected() {
    let service = TerminalService::default();
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "cat > /dev/null"]);
    let (session_id, mut rx) = service
        .pty_manager()
        .spawn(cmd, 80, 24)
        .expect("spawn cat child");

    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let large_paste = vec![b'A'; 200_000];
    let op = service
        .write_input_operation(&session_id, 0, large_paste)
        .expect("write_input_operation returns op");
    let res = op.await;
    assert!(res.is_ok(), "large paste must succeed: {:?}", res.err());

    let _ = service.close_session(&session_id).await;
    let _ = timeout(Duration::from_secs(2), drain).await;
}

#[test]
fn writing_to_an_unknown_session_still_fails_synchronously() {
    let service = TerminalService::default();
    let res = service.write_input_operation("nope", 0, b"x".to_vec());
    // The Ok side is a boxed future with no Debug impl, so report only the error.
    let err = res.err();
    assert!(
        matches!(err, Some(PtyError::SessionNotFound(ref id)) if id == "nope"),
        "expected PtyError::SessionNotFound(\"nope\"), got: {err:?}"
    );
}

#[test]
fn a_published_gap_records_the_hole_an_attach_must_see() {
    let service = TerminalService::default();
    let _output = service.output_hub().register_session("gapgy");
    service
        .output_hub()
        .publish("gapgy", b"before\r\n".to_vec());

    assert!(service.output_hub().publish_gap("gapgy").is_some());

    // A pane that believed it had everything up to sequence 1 is told the history has a hole and
    // where output resumes, rather than being served a seamless-looking splice.
    let attachment = service
        .attach_with_sequence("gapgy", Some(1))
        .expect("attach after the gap");
    assert!(attachment.snapshot.history_incomplete);
    let gap = attachment
        .snapshot
        .gap
        .expect("a stale attach is told where output resumes");
    assert!(gap.available_from_sequence > gap.requested_after_sequence);

    // The seam is visible in the replayed history, not just in the structured field.
    assert!(
        attachment
            .snapshot
            .history
            .windows(9)
            .any(|window| window == b"[Ferryx: "),
        "the replay carries the gap seam text"
    );

    // A full replay carries the seam too, flagged so the pane knows the history is incomplete.
    let full = service
        .attach_with_sequence("gapgy", None)
        .expect("full replay");
    assert!(full.snapshot.history_incomplete);
    assert!(full
        .snapshot
        .history
        .windows(9)
        .any(|window| window == b"[Ferryx: "));
}

#[test]
fn a_gap_is_published_for_no_session_the_hub_never_saw() {
    let service = TerminalService::default();
    assert!(
        service
            .output_hub()
            .publish_gap("never-registered")
            .is_none(),
        "an unknown session has no sequence axis to place a gap on"
    );
}

/// A checkpoint names the absolute keeper log offset its state covers. The pair is read under one
/// hub lock, so no publish can land between them: publishing again moves both. A position exists only
/// once logged bytes were applied, and a gap clears it until the next logged chunk.
#[cfg(unix)]
#[test]
fn checkpoint_snapshot_pairs_the_state_with_the_log_offset_it_covers() {
    let service = TerminalService::default();
    let hub = service.output_hub();
    let _output = hub.register_session("checkpointed");

    // Nothing logged yet: no log position describes the state, so there is nothing to commit.
    assert!(service.checkpoint_snapshot("checkpointed").is_none());
    // Unlogged output (a direct PTY) does not invent one either.
    hub.publish("checkpointed", b"direct\r\n".to_vec());
    assert!(service.checkpoint_snapshot("checkpointed").is_none());

    // A chunk read at log offset 40_000 puts the state at the log byte just past it.
    hub.publish_logged_with_replies("checkpointed", 40_000, b"hello\r\n".to_vec(), None);
    let (bytes, offset) = service
        .checkpoint_snapshot("checkpointed")
        .expect("a checkpoint after logged output");
    assert_eq!(
        offset, 40_007,
        "the offset is the absolute log position, not a hub byte count"
    );
    let snapshot: ferryx_terminal::output_hub::SessionHubSnapshot =
        serde_json::from_slice(&bytes).expect("the checkpoint deserializes");
    assert!(snapshot
        .chunks
        .iter()
        .any(|chunk| &chunk.bytes[..] == b"hello\r\n"));

    // A gap leaves the state without a log position until output resumes; the next chunk's offset
    // (past the dropped bytes) is what the state then covers.
    assert!(hub.publish_gap("checkpointed").is_some());
    assert!(service.checkpoint_snapshot("checkpointed").is_none());
    hub.publish_logged_with_replies("checkpointed", 50_000, b"after".to_vec(), None);
    let (_bytes, after_gap) = service
        .checkpoint_snapshot("checkpointed")
        .expect("a checkpoint after the gap");
    assert_eq!(after_gap, 50_005);

    assert!(
        service.checkpoint_snapshot("never-registered").is_none(),
        "a session the hub never saw has no state to commit"
    );
}
