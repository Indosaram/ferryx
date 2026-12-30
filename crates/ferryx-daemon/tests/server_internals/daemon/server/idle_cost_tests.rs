use super::*;

/// Waits for a marker the pane itself prints: a protocol handshake, not a delay.
async fn output_until(output: &mut tokio::sync::mpsc::Receiver<Vec<u8>>, marker: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut seen = Vec::new();
        while let Some(chunk) = output.recv().await {
            seen.extend(chunk);
            if String::from_utf8_lossy(&seen).contains(marker) {
                return;
            }
        }
        panic!("PTY closed before {marker}");
    })
    .await
    .expect("pane marker");
}

/// An idle pane costs the foreground observer nothing: after the listing a new pane gets, it
/// takes no listing at all until the pane does something, and a program taking the pane's
/// foreground is listed as soon as its output wakes the observer.
#[tokio::test]
async fn an_idle_session_takes_no_listing_until_activity_wakes_the_observer() {
    let server = Arc::new(DaemonServer::new());
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, mut output) = server
        .terminal_service
        .pty_manager()
        .spawn(command, 80, 24)
        .unwrap();
    let session = server.terminal_service.get_session(&id).unwrap();
    // The quotes keep the echoed command line from containing the marker itself.
    session
        .write_input(b"stty -echo; PS1='SHELL_''READY>'\n")
        .unwrap();
    output_until(&mut output, "SHELL_READY>").await;

    let (listed_tx, mut listed) = tokio::sync::mpsc::unbounded_channel::<()>();
    server.spawn_foreground_observer_with(Arc::new(move || {
        let _ = listed_tx.send(());
        crate::terminal::foreground::capture_process_snapshot()
    }));
    tokio::time::timeout(Duration::from_secs(10), listed.recv())
        .await
        .expect("a new pane is listed once")
        .unwrap();
    // The shell sits idle at its prompt. The absence of a listing is the behavior under
    // test, so it is observed over a bounded window longer than the old 2 s idle refresh
    // and the 300 ms settle.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), listed.recv())
            .await
            .is_err(),
        "an idle pane must take no listing"
    );

    // A program takes the foreground. This pane's output does not pass through the hub, so
    // the input is recorded the way the daemon's Write request records it; the touch wakes
    // the observer, the marker changes and the pane is listed without waiting for a refresh.
    session.write_input(b"sleep 30\n").unwrap();
    server.terminal_service.output_hub().touch_activity(&id);
    tokio::time::timeout(Duration::from_secs(2), listed.recv())
        .await
        .expect("activity wakes the observer into a listing")
        .unwrap();

    session.write_input(b"\x03").unwrap();
    output_until(&mut output, "SHELL_READY>").await;
    session.write_input(b"exit\n").unwrap();
    server
        .terminal_service
        .pty_manager()
        .close_session(&id)
        .await
        .unwrap();
    drop(output);
}

/// A listing that cannot tell what a silent pane runs is followed by another without activity,
/// and a pane whose answer stays unknown stops asking.
#[tokio::test]
async fn an_unknown_answer_asks_for_two_more_listings_and_no_more() {
    // Listings taken before the pane exists show nothing of it: its foreground is unknown.
    let stale: Vec<_> = (0..3)
        .map(|_| crate::terminal::foreground::capture_process_snapshot().unwrap())
        .collect();
    let stale = parking_lot::Mutex::new(stale);
    let server = Arc::new(DaemonServer::new());
    let mut command = portable_pty::CommandBuilder::new("/bin/bash");
    command.args(["--noprofile", "--norc", "-i"]);
    let (id, output) = server
        .terminal_service
        .pty_manager()
        .spawn(command, 80, 24)
        .unwrap();

    let (listed_tx, mut listed) = tokio::sync::mpsc::unbounded_channel::<()>();
    server.spawn_foreground_observer_with(Arc::new(move || {
        let _ = listed_tx.send(());
        match stale.lock().pop() {
            Some(snapshot) => Ok(snapshot),
            None => crate::terminal::foreground::capture_process_snapshot(),
        }
    }));
    for listing in 1..=3 {
        tokio::time::timeout(Duration::from_secs(10), listed.recv())
            .await
            .unwrap_or_else(|_| panic!("listing {listing} of a pane with an unknown foreground"))
            .unwrap();
    }
    // This pane's output does not pass through the hub, so a late prompt wakes nothing. The
    // absence of a listing is the behavior under test: observed over a window longer than
    // the 2 s between two listings of one pane.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), listed.recv())
            .await
            .is_err(),
        "a pane that stays unknown must stop asking"
    );

    server
        .terminal_service
        .pty_manager()
        .close_session(&id)
        .await
        .unwrap();
    drop(output);
}

/// The listing rate an active pane earns: each touch asks for one listing once the burst
/// settles, and a pane that never stops gets at most one per interval.
#[test]
fn activity_listings_settle_and_respect_the_interval() {
    let start = tokio::time::Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut watch = ForegroundWatch {
        last_activity: Some(at(0)),
        wanted_since: Some(at(0)),
        last_listed: None,
        unknown_answers: 0,
    };
    assert_eq!(
        watch.listing_due_at(),
        Some(at(300)),
        "listed once the burst settles"
    );
    watch.last_activity = Some(at(1_900));
    assert_eq!(
        watch.listing_due_at(),
        Some(at(2_000)),
        "a burst that never settles is listed after one interval"
    );
    watch.last_listed = Some(at(1_000));
    watch.last_activity = Some(at(1_100));
    assert_eq!(
        watch.listing_due_at(),
        Some(at(3_000)),
        "never twice within an interval"
    );
    watch.wanted_since = None;
    assert_eq!(watch.listing_due_at(), None, "no activity, no listing");
    assert!(watch.trailing(at(2_000)));
    assert!(!watch.trailing(at(2_100)));
}

/// A successor's lock wait sleeps between attempts; on a current_thread runtime another
/// task must keep running while it waits.
#[tokio::test]
async fn lock_wait_does_not_block_the_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("daemon.lock");
    let held = acquire_daemon_locks_until(None, &legacy, None).expect("predecessor lock");

    let mut wait = Box::pin(acquire_daemon_locks_off_runtime(
        None,
        legacy.clone(),
        Some(std::time::Instant::now() + Duration::from_secs(10)),
    ));
    let yielded = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(wait.as_mut(), cx).is_pending())
    })
    .await;
    drop(held);
    assert!(
        yielded,
        "the lock wait ran to its deadline on the runtime thread instead of yielding"
    );

    let locks = tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("wait ends once the predecessor releases")
        .expect("lock acquired after release");
    drop(locks);
}
