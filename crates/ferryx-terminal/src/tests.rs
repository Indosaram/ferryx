use super::*;
use portable_pty::CommandBuilder;
use std::time::Duration;
use tokio::time::timeout;

#[cfg(unix)]
async fn wait_for_session_removal(manager: &PtyManager, session_id: &str) {
    let removal = manager.removal_notify();
    timeout(Duration::from_secs(5), async {
        while manager.has_session(session_id) {
            let notified = removal.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !manager.has_session(session_id) {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("session should be removed from registry");
}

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
async fn test_spawn_write_echo_and_read() {
    let manager = PtyManager::new();
    let cmd = test_shell();
    let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("failed to spawn");

    assert!(manager.has_session(&session_id));
    assert!(manager.is_alive(&session_id).unwrap_or(false));

    #[cfg(unix)]
    manager
        .write_input(&session_id, b"echo hello\n")
        .expect("failed to write input");

    let mut accumulated = Vec::new();
    let mut found = false;
    #[cfg(not(unix))]
    let mut dsr_answered = false;

    timeout(Duration::from_secs(5), async {
        while let Some(chunk) = rx.recv().await {
            accumulated.extend_from_slice(&chunk);
            #[cfg(not(unix))]
            if !dsr_answered && accumulated.windows(4).any(|w| w == b"\x1b[6n") {
                dsr_answered = true;
                manager
                    .write_input(&session_id, b"\x1b[1;1R")
                    .expect("write DSR response");
                manager
                    .write_input(&session_id, b"echo hello\r")
                    .expect("write command input");
            }
            let text = String::from_utf8_lossy(&accumulated);
            if text.contains("hello") {
                found = true;
                break;
            }
        }
    })
    .await
    .expect("output arrived before timeout");

    assert!(
        found,
        "Expected output containing 'hello', got: {}",
        String::from_utf8_lossy(&accumulated)
    );

    manager
        .close_session(&session_id)
        .await
        .expect("close failed");
}

#[tokio::test]
async fn test_resize() {
    let manager = PtyManager::new();
    let cmd = test_shell();
    let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("failed to spawn");

    let session = manager.get_session(&session_id).expect("session not found");
    assert_eq!(session.get_size(), (80, 24));

    manager
        .resize(&session_id, 120, 40)
        .expect("failed to resize");
    assert_eq!(session.get_size(), (120, 40));

    manager
        .resize(&session_id, 200, 60)
        .expect("failed to resize second time");
    assert_eq!(session.get_size(), (200, 60));

    manager
        .close_session(&session_id)
        .await
        .expect("close failed");
}

// `stty` is a POSIX utility: cmd.exe has no way to report the tty size this test asserts.
#[cfg(unix)]
#[tokio::test]
async fn resize_is_observed_by_the_child_shell() {
    let manager = PtyManager::new();
    let cmd = test_shell();
    let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("failed to spawn");

    manager
        .resize(&session_id, 120, 40)
        .expect("failed to resize");

    manager
        .write_input(&session_id, b"stty size\n")
        .expect("failed to write input");

    let mut accumulated = Vec::new();
    let mut found = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(500), rx.recv()).await {
            Ok(Some(chunk)) => {
                accumulated.extend_from_slice(&chunk);
                let text = String::from_utf8_lossy(&accumulated);
                if text.contains("40 120") {
                    found = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => continue,
        }
    }

    let output_text = String::from_utf8_lossy(&accumulated);
    assert!(
        found,
        "Expected child shell to report '40 120', got: {output_text}"
    );

    manager
        .close_session(&session_id)
        .await
        .expect("close failed");
}

#[tokio::test]
async fn test_kill() {
    let manager = PtyManager::new();
    let cmd = test_shell();
    let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("failed to spawn");

    assert!(manager.has_session(&session_id));
    let pid = manager
        .get_session(&session_id)
        .and_then(|s| s.pid())
        .expect("pid must exist");

    assert!(pid > 0);

    manager
        .close_session(&session_id)
        .await
        .expect("failed to close session");
    assert!(!manager.has_session(&session_id));
}

#[tokio::test]
async fn test_multiple_concurrent_sessions() {
    let manager = PtyManager::new();

    let cmd1 = test_shell();
    let (id1, mut rx1) = manager.spawn(cmd1, 80, 24).expect("failed to spawn 1");

    let cmd2 = test_shell();
    let (id2, mut rx2) = manager.spawn(cmd2, 80, 24).expect("failed to spawn 2");

    assert_ne!(id1, id2);
    assert_eq!(manager.session_count(), 2);

    #[cfg(unix)]
    {
        manager
            .write_input(&id1, b"echo session_one\n")
            .expect("write 1");
        manager
            .write_input(&id2, b"echo session_two\n")
            .expect("write 2");
    }

    let mut text1 = Vec::new();
    let mut text2 = Vec::new();
    let mut found1 = false;
    let mut found2 = false;
    #[cfg(not(unix))]
    let mut dsr1_answered = false;
    #[cfg(not(unix))]
    let mut dsr2_answered = false;

    timeout(Duration::from_secs(5), async {
        while !found1 || !found2 {
            tokio::select! {
                Some(chunk) = rx1.recv(), if !found1 => {
                    text1.extend_from_slice(&chunk);
                    #[cfg(not(unix))]
                    if !dsr1_answered && text1.windows(4).any(|w| w == b"\x1b[6n") {
                        dsr1_answered = true;
                        manager
                            .write_input(&id1, b"\x1b[1;1R")
                            .expect("write DSR response 1");
                        manager
                            .write_input(&id1, b"echo session_one\r")
                            .expect("write command 1");
                    }
                    if String::from_utf8_lossy(&text1).contains("session_one") {
                        found1 = true;
                    }
                }
                Some(chunk) = rx2.recv(), if !found2 => {
                    text2.extend_from_slice(&chunk);
                    #[cfg(not(unix))]
                    if !dsr2_answered && text2.windows(4).any(|w| w == b"\x1b[6n") {
                        dsr2_answered = true;
                        manager
                            .write_input(&id2, b"\x1b[1;1R")
                            .expect("write DSR response 2");
                        manager
                            .write_input(&id2, b"echo session_two\r")
                            .expect("write command 2");
                    }
                    if String::from_utf8_lossy(&text2).contains("session_two") {
                        found2 = true;
                    }
                }
                else => break,
            }
        }
    })
    .await
    .expect("concurrent output arrived before timeout");

    assert!(
        found1,
        "Session 1 output: {}",
        String::from_utf8_lossy(&text1)
    );
    assert!(
        found2,
        "Session 2 output: {}",
        String::from_utf8_lossy(&text2)
    );

    manager.close_session(&id1).await.expect("close 1");
    manager.close_session(&id2).await.expect("close 2");
}

#[tokio::test]
async fn test_session_lifecycle_and_errors() {
    let manager = PtyManager::new();

    // Invalid session operations
    let non_existent = "non-existent-session-id";
    assert!(!manager.has_session(non_existent));
    assert!(matches!(
        manager.write_input(non_existent, b"test"),
        Err(PtyError::SessionNotFound(_))
    ));
    assert!(matches!(
        manager.resize(non_existent, 80, 24),
        Err(PtyError::SessionNotFound(_))
    ));
    assert!(matches!(
        manager.kill(non_existent),
        Err(PtyError::SessionNotFound(_))
    ));
    assert!(matches!(
        manager.is_alive(non_existent),
        Err(PtyError::SessionNotFound(_))
    ));

    // Custom session ID
    let custom_id = "custom-pty-123";
    let cmd = test_shell();
    let _rx = manager
        .spawn_with_id(custom_id, cmd, 80, 24)
        .expect("failed spawn with id");

    assert!(manager.has_session(custom_id));
    let sessions = manager.list_sessions();
    assert!(sessions.contains(&custom_id.to_string()));

    manager
        .close_session(custom_id)
        .await
        .expect("close failed");
    assert!(!manager.has_session(custom_id));
}

#[tokio::test]
async fn test_lifecycle_poll_interval_is_relaxed_and_event_driven() {
    assert!(
        EXIT_FALLBACK_POLL_INTERVAL >= Duration::from_millis(250),
        "Lifecycle watcher poll interval must be relaxed (>= 250ms), got {:?}",
        EXIT_FALLBACK_POLL_INTERVAL
    );

    let manager = PtyManager::new();
    let mut cmd = test_shell();
    #[cfg(unix)]
    {
        cmd.arg("-c");
        cmd.arg("exit 42");
    }
    #[cfg(not(unix))]
    {
        cmd.arg("/c");
        cmd.arg("exit 42");
    }

    let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let session = manager.get_session(&session_id).expect("session");

    // Windows ConPTY emits ESC[6n (DSR query) and waits for ESC[1;1R before starting the child.
    // Respond to DSR in the fixture using accumulated bytes so fragmented DSR queries are handled,
    // and wait for session exit and registry removal via the removal_notify event.
    let removal = manager.removal_notify();
    #[cfg(not(unix))]
    let mut accumulated = Vec::new();
    #[cfg(not(unix))]
    let mut dsr_answered = false;
    let mut rx_closed = false;
    timeout(Duration::from_secs(5), async {
        while manager.has_session(&session_id) {
            let notified = removal.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !manager.has_session(&session_id) {
                break;
            }
            tokio::select! {
                chunk = rx.recv(), if !rx_closed => {
                    match chunk {
                        Some(chunk) => {
                            #[cfg(not(unix))]
                            {
                                accumulated.extend_from_slice(&chunk);
                                if !dsr_answered && accumulated.windows(4).any(|w| w == b"\x1b[6n") {
                                    dsr_answered = true;
                                    manager
                                        .write_input(&session_id, b"\x1b[1;1R")
                                        .expect("write DSR response");
                                }
                            }
                            #[cfg(unix)]
                            {
                                let _ = chunk;
                            }
                        }
                        None => {
                            rx_closed = true;
                        }
                    }
                }
                _ = &mut notified => {
                    if !manager.has_session(&session_id) {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("session should exit and be removed from registry");
    assert_eq!(
        session.state(),
        PtySessionState::Exited {
            code: Some(42),
            reason: ExitReason::NormalExit,
        },
        "exit code must be accurately captured"
    );
    assert!(session.is_reaped(), "child process must be reaped");
}

// The payload is POSIX shell (`sleep`, `;`), which cmd.exe cannot express.
#[cfg(unix)]
#[tokio::test]
async fn natural_child_exit_auto_removes_session_and_records_exit_code() {
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.arg("-c");
    cmd.arg("sleep 0.1; exit 7");

    let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let session = manager.get_session(&session_id).expect("session");

    wait_for_session_removal(&manager, &session_id).await;
    assert_eq!(
        session.state(),
        PtySessionState::Exited {
            code: Some(7),
            reason: ExitReason::NormalExit,
        },
        "natural exit must be reaped and persisted in lifecycle state"
    );
    assert!(session.is_reaped(), "child handle must be reaped");
}

#[cfg(unix)]
#[tokio::test]
async fn a_child_killed_from_outside_records_the_signal() {
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.arg("-c");
    cmd.arg("kill -KILL $$");

    let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let session = manager.get_session(&session_id).expect("session");

    wait_for_session_removal(&manager, &session_id).await;
    assert!(matches!(
        session.state(),
        PtySessionState::Exited {
            reason: ExitReason::Signalled { signal: 9 },
            ..
        }
    ));
}

// The POSIX `sleep 30` keep-alive is what gives close a live child to kill; cmd.exe exits at once.
#[cfg(unix)]
#[tokio::test]
async fn explicit_close_kills_reaps_and_removes_session() {
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.arg("-c");
    cmd.arg("sleep 30");

    let (session_id, _rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let session = manager.get_session(&session_id).expect("session");

    manager.close_session(&session_id).await.expect("close");

    assert!(!manager.has_session(&session_id));
    assert!(matches!(
        session.state(),
        PtySessionState::Exited {
            reason: ExitReason::UserClosed,
            ..
        }
    ));
    assert!(session.is_reaped(), "explicit close must reap the child");
}

/// Starts a shell whose child ignores hangup and TERM (as `nohup job &` does) and returns the
/// session and the child's pid once it runs.
///
/// The shell prints the subshell's pid the moment it forks, so the pid can be read before the
/// subshell's `exec sleep 300` lands: a loaded host schedules the reader first, and a one-shot
/// `kill(pid, 0)` in that window reports ESRCH for a child that is still starting. Poll for the
/// child to exist before returning it.
#[cfg(unix)]
async fn pane_with_a_child_that_ignores_hangup(manager: &PtyManager) -> (String, i32) {
    let mut cmd = test_shell();
    cmd.arg("-c");
    cmd.arg("(trap '' HUP TERM; exec sleep 300) & echo \"child:$!:\"; wait");
    let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let mut seen = Vec::new();
    let child: i32 = timeout(Duration::from_secs(5), async {
        loop {
            let chunk = rx.recv().await.expect("output before the child pid");
            seen.extend_from_slice(&chunk);
            let text = String::from_utf8_lossy(&seen).into_owned();
            if let Some(rest) = text.split("child:").nth(1) {
                if let Some((pid, _)) = rest.split_once(':') {
                    return pid.trim().parse().expect("child pid");
                }
            }
        }
    })
    .await
    .expect("child pid printed");
    timeout(Duration::from_secs(5), async {
        // SAFETY: signal 0 only checks that the pid exists.
        while unsafe { libc::kill(child, 0) } != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the child runs before the close");
    (session_id, child)
}

// A pane the owner closes keeps the work he detached from it, as a terminal emulator does.
//
// The shell exits on the close's SIGHUP and is reaped, so the close's mandatory KILL escalation
// never runs and nothing signals the detached child. The child is re-parented when the shell dies,
// and a one-shot `kill(pid, 0)` after the close can land in the re-parenting window on a loaded
// host and report ESRCH for a child that is in fact still running: poll for the child to answer.
#[cfg(unix)]
#[tokio::test]
async fn an_ordinary_close_keeps_a_child_that_ignores_hangup() {
    let manager = PtyManager::new();
    let (session_id, child) = pane_with_a_child_that_ignores_hangup(&manager).await;

    manager.close_session(&session_id).await.expect("close");

    let alive = timeout(Duration::from_secs(5), async {
        // SAFETY: signal 0 only checks that the pid exists.
        while unsafe { libc::kill(child, 0) } != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    // SAFETY: the check above settled; end the child the test started.
    unsafe { libc::kill(child, libc::SIGKILL) };
    assert!(alive, "an ordinary close must not end detached work");
}

// A stop of the pane's work ends what it started, also a child that ignores hangup and TERM and
// outlives the shell (which exits on SIGHUP, so the close's KILL phase never runs).
#[cfg(unix)]
#[tokio::test]
async fn a_stop_close_ends_a_child_that_ignores_hangup_and_outlives_the_shell() {
    let manager = PtyManager::new();
    let (session_id, child) = pane_with_a_child_that_ignores_hangup(&manager).await;

    manager
        .close_session_for(&session_id, ClosePurpose::Stop)
        .await
        .expect("close");

    // A killed child stays a zombie until its new parent reaps it, and a container's PID 1 may
    // never reap it: a zombie has ended. A child the close left running is still there at the bound.
    let gone = timeout(Duration::from_secs(5), async {
        // SAFETY: signal 0 only checks that the pid exists.
        while unsafe { libc::kill(child, 0) } == 0 && !crate::foreground::tree::zombie(child as u32)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !gone {
        unsafe { libc::kill(child, libc::SIGKILL) };
    }
    assert!(gone, "a stop must end the child the pane started");
}

#[tokio::test]
async fn close_session_is_idempotent() {
    let manager = PtyManager::new();
    let (session_id, _rx) = manager.spawn(test_shell(), 80, 24).expect("spawn");

    manager
        .close_session(&session_id)
        .await
        .expect("first close");
    manager
        .close_session(&session_id)
        .await
        .expect("second close");
    assert!(!manager.has_session(&session_id));
}

// The POSIX `sleep 30` keep-alive keeps a live child for the drop cleanup; cmd.exe exits at once.
#[cfg(unix)]
#[tokio::test]
async fn dropped_output_receiver_still_cleans_reader_and_session() {
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.arg("-c");
    cmd.arg("sleep 30");

    let (session_id, rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let session = manager.get_session(&session_id).expect("session");
    drop(rx);

    wait_for_session_removal(&manager, &session_id).await;
    assert!(session.is_reader_finished(), "reader task must finish");
    assert!(session.is_reaped(), "receiver-drop cleanup must reap child");
    assert!(matches!(
        session.state(),
        PtySessionState::Exited {
            reason: ExitReason::Crashed,
            ..
        }
    ));
}

#[tokio::test]
async fn fast_spawn_close_race_is_safe() {
    let manager = PtyManager::new();

    for _ in 0..16 {
        let (session_id, _rx) = manager.spawn(test_shell(), 80, 24).expect("spawn");
        manager.close_session(&session_id).await.expect("close");
        assert!(!manager.has_session(&session_id));
    }

    assert_eq!(manager.session_count(), 0);
}

// SIGINT and foreground process groups are POSIX concepts; Windows has no equivalent signal.
//
// The interrupt is sent only once the child has its own INT handler and says so: a shell that is
// still starting may take the signal in its startup handler and then exec the command without
// acting on it. The child spins on shell builtins, so it never enters a blocking call after its
// last check for a pending signal, and its exit code shows that the interrupt ended it.
#[cfg(unix)]
#[tokio::test]
async fn interrupt_signal_targets_foreground_pty_process_group() {
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.arg("-c");
    cmd.arg("trap 'exit 7' INT; echo READY; while :; do :; done");

    let (session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn");
    let session = manager.get_session(&session_id).expect("session");
    timeout(Duration::from_secs(20), async {
        let mut seen = Vec::new();
        while !seen.windows(5).any(|window| window == b"READY") {
            seen.extend_from_slice(&rx.recv().await.expect("the child is running"));
        }
    })
    .await
    .expect("the child installed its INT handler");
    manager
        .signal(&session_id, TerminalSignal::Interrupt)
        .expect("interrupt");

    wait_for_session_removal(&manager, &session_id).await;
    assert_eq!(
        session.state(),
        PtySessionState::Exited {
            code: Some(7),
            reason: ExitReason::NormalExit,
        },
        "the child's INT handler ended it"
    );
}

// `$TERM` is a POSIX environment contract; cmd.exe children carry no equivalent.
#[cfg(unix)]
#[tokio::test]
async fn spawned_pty_advertises_a_real_terminal_type() {
    // A PTY is a real terminal, so TERM must never be inherited as `dumb` from a GUI-launched
    // daemon: agent TUIs downgrade to non-interactive mode and stop reporting their state.
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.args(["-c", "printf 'TERMIS<%s>' \"$TERM\""]);
    let (_session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn");

    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(tokio::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(chunk)) => {
                seen.push_str(&String::from_utf8_lossy(&chunk));
                if seen.contains("TERMIS<") && seen.contains('>') {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let start = seen.find("TERMIS<").expect("shell reported TERM") + "TERMIS<".len();
    let rest = &seen[start..];
    let term = &rest[..rest.find('>').expect("terminated marker")];
    assert_ne!(term, "dumb", "a PTY must not advertise TERM=dumb");
    assert!(
        term.starts_with("xterm"),
        "expected an xterm-family TERM, got {term}"
    );
}

// `$COLORTERM` is a POSIX environment contract; cmd.exe children carry no equivalent.
#[cfg(unix)]
#[tokio::test]
async fn spawned_pty_advertises_truecolor_support() {
    // TERM=xterm-256color only claims 256 indexed colors. Truecolor-capable agent TUIs read
    // COLORTERM to decide, and render a degraded monochrome palette when it is absent.
    let manager = PtyManager::new();
    let mut cmd = test_shell();
    cmd.args(["-c", "printf 'CTIS<%s>' \"$COLORTERM\""]);
    let (_session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn");

    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(tokio::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(chunk)) => {
                seen.push_str(&String::from_utf8_lossy(&chunk));
                if seen.contains("CTIS<") && seen.contains('>') {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let start = seen.find("CTIS<").expect("shell reported COLORTERM") + "CTIS<".len();
    let rest = &seen[start..];
    let colorterm = &rest[..rest.find('>').expect("terminated marker")];
    assert_eq!(
        colorterm, "truecolor",
        "a PTY must advertise truecolor so agent TUIs keep their full palette"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_pty_advertises_ghostty_and_kitty_without_desktop_features() {
    async fn capture(overrides: &[(&str, &str)]) -> String {
        let manager = PtyManager::new();
        let mut cmd = test_shell();
        cmd.args([
            "-c",
            "printf 'TP<%s>PIP<%s>END' \"$TERM_PROGRAM\" \"$PI_IMAGE_PROTOCOL\"",
        ]);
        cmd.env_remove("TERM_PROGRAM");
        cmd.env_remove("PI_IMAGE_PROTOCOL");
        for (key, value) in overrides {
            cmd.env(*key, *value);
        }
        let (_session_id, mut rx) = manager.spawn(cmd, 80, 24).expect("spawn");

        let mut seen = String::new();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(tokio::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(chunk)) => {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                    if seen.contains("END") {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        seen
    }

    let default_env = capture(&[]).await;
    assert!(
        default_env.contains("TP<ghostty>PIP<kitty>END"),
        "expected default Ghostty/Kitty env on headless daemon PTY, got {default_env:?}"
    );

    let custom_env = capture(&[
        ("TERM_PROGRAM", "custom-term"),
        ("PI_IMAGE_PROTOCOL", "none"),
    ])
    .await;
    assert!(
        custom_env.contains("TP<custom-term>PIP<none>END"),
        "expected explicit overrides to be preserved, got {custom_env:?}"
    );
}
