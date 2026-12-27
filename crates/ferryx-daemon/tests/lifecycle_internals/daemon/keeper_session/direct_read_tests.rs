use super::*;
use ferryx_ptykeeper::handoff::HandoffClient;

const WAIT: Duration = Duration::from_secs(60);

/// A real keeper server in this process, on its own socket in `dir`.
fn start_keeper(dir: &Path) {
    let uid = unsafe { libc::getuid() };
    let endpoint = ferryx_ptykeeper::endpoint::Endpoint::new(dir, uid).expect("endpoint");
    let listener = endpoint.bind().expect("bind the keeper socket");
    let keeper = Arc::new(ferryx_ptykeeper::keeper::Keeper::with_default_budget(
        "direct-read-test",
    ));
    let state = Arc::new(ferryx_ptykeeper::server::ServerState::new(keeper, uid));
    std::thread::spawn(move || ferryx_ptykeeper::server::serve(listener, state, endpoint));
}

/// Appends one received item to `seen`. A spawned session starts at log offset 0 and has no
/// gap here, so every chunk must start exactly at the log offset the bytes before it end at.
fn take(item: KeeperOutput, seen: &mut Vec<u8>) {
    match item {
        KeeperOutput::Bytes { offset, data } => {
            assert_eq!(
                offset,
                seen.len() as u64,
                "a chunk carries the log offset of its first byte"
            );
            seen.extend(data);
        }
        KeeperOutput::Gap => panic!("no gap was expected"),
    }
}

fn await_bytes(
    rx: &mut tokio::sync::mpsc::Receiver<KeeperOutput>,
    seen: &mut Vec<u8>,
    needle: &[u8],
) {
    let deadline = Instant::now() + WAIT;
    while !seen.windows(needle.len()).any(|window| window == needle) {
        assert!(
            Instant::now() < deadline,
            "{:?} never reached the receiver",
            String::from_utf8_lossy(needle)
        );
        match rx.try_recv() {
            Ok(item) => take(item, seen),
            Err(_) => std::thread::yield_now(),
        }
    }
}

fn await_direct_readers(runtime: &KeeperRuntime, count: usize) {
    let deadline = Instant::now() + WAIT;
    while *runtime.handoff.active.lock() != count {
        assert!(
            Instant::now() < deadline,
            "the pump never held {count} PTY(s)"
        );
        std::thread::yield_now();
    }
}

#[test]
fn a_keeper_session_is_read_directly_and_given_back_for_a_handover() {
    let dir = tempfile::tempdir().expect("runtime dir");
    start_keeper(dir.path());
    let ownership = Arc::new(KeeperOwnership::new(
        OwnershipStore::in_runtime_dir(dir.path()),
        CheckpointCadence::default(),
    ));
    let runtime = KeeperRuntime::new(KeeperSessionHost::new(dir.path()), ownership);
    let spec = KeeperSpawnSpec {
        session_id: "direct-1".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf READY; exec cat".into(),
        ],
        env: Vec::new(),
        cwd: None,
        cols: 80,
        rows: 24,
        request_id: "direct-1-spawn".into(),
    };
    let (_record, mut rx) = runtime.spawn(&spec).expect("spawn");
    let mut seen = Vec::new();
    await_bytes(&mut rx, &mut seen, b"READY");
    await_direct_readers(&runtime, 1);
    runtime.write_input("direct-1", b"hello\n").expect("write");
    await_bytes(&mut rx, &mut seen, b"hello");

    // Handover: the PTY goes back, and a successor (here a rival connection) can take it.
    assert!(
        runtime.release_direct_readers(),
        "every direct reader stopped"
    );
    assert_eq!(*runtime.handoff.active.lock(), 0);
    let epoch = runtime.current_epoch("direct-1").expect("epoch");
    let mut rival =
        HandoffClient::connect(&KeeperClient::socket_path(dir.path())).expect("connect");
    let mut taken = rival
        .acquire("direct-1", epoch)
        .expect("the released PTY can be acquired");
    taken.stop_writing();
    assert!(
        !rival.release("direct-1").expect("release"),
        "a clean handoff writes no gap"
    );
    drop(taken);

    // The handover did not commit: the pump pages the keeper, then reads directly again.
    runtime.resume_direct_readers();
    runtime.write_input("direct-1", b"again\n").expect("write");
    await_bytes(&mut rx, &mut seen, b"again");
    await_direct_readers(&runtime, 1);
    runtime.write_input("direct-1", b"third\n").expect("write");
    await_bytes(&mut rx, &mut seen, b"third");

    // Every byte the keeper's log holds reached the receiver once, in order.
    let deadline = Instant::now() + WAIT;
    loop {
        let reply = runtime
            .host
            .replay_page("direct-1", epoch, 0)
            .expect("replay");
        let logged: Vec<u8> = replay_events(reply)
            .into_iter()
            .flat_map(|event| match event {
                AttachedEvent::Output { data, .. } => data,
                AttachedEvent::Gap { .. } => panic!("no gap was expected"),
            })
            .collect();
        while let Ok(item) = rx.try_recv() {
            take(item, &mut seen);
        }
        if logged == seen {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "receiver {:?} != log {:?}",
            String::from_utf8_lossy(&seen),
            String::from_utf8_lossy(&logged)
        );
        std::thread::yield_now();
    }
    runtime.close("direct-1").expect("close");
}

/// F2 M4: an idle direct reader sleeps in `poll` with no timeout, so nothing but an event can
/// end its wait. The session's close is one: dropping the runtime's entry for the session (what
/// `close` does once the keeper confirmed) wakes it, and it gives the PTY back.
#[test]
fn an_idle_direct_reader_is_woken_by_its_sessions_close_not_by_a_timer() {
    let dir = tempfile::tempdir().expect("runtime dir");
    start_keeper(dir.path());
    let ownership = Arc::new(KeeperOwnership::new(
        OwnershipStore::in_runtime_dir(dir.path()),
        CheckpointCadence::default(),
    ));
    let runtime = KeeperRuntime::new(KeeperSessionHost::new(dir.path()), ownership);
    let spec = KeeperSpawnSpec {
        session_id: "idle-1".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf READY; exec cat".into(),
        ],
        env: Vec::new(),
        cwd: None,
        cols: 80,
        rows: 24,
        request_id: "idle-1-spawn".into(),
    };
    let (_record, mut rx) = runtime.spawn(&spec).expect("spawn");
    let mut seen = Vec::new();
    await_bytes(&mut rx, &mut seen, b"READY");
    await_direct_readers(&runtime, 1);
    runtime.wakes.lock().remove("idle-1");
    await_direct_readers(&runtime, 0);
    runtime.close("idle-1").expect("close");
}

/// Live fleet QA 2026.1215.90 (O1): a keeper pane whose shell exited stayed `running: true` for
/// the life of the daemon. The keeper answered `UNKNOWN_SESSION` and the pump ended, but the
/// runtime kept its entries for the session, so every listing still reported it served. The
/// pump's end must drop them, and retire the session the keeper still held for the exited child.
#[test]
fn an_exited_keeper_pane_is_no_longer_served_once_its_output_ends() {
    let dir = tempfile::tempdir().expect("runtime dir");
    start_keeper(dir.path());
    let ownership = Arc::new(KeeperOwnership::new(
        OwnershipStore::in_runtime_dir(dir.path()),
        CheckpointCadence::default(),
    ));
    let runtime = KeeperRuntime::new(KeeperSessionHost::new(dir.path()), ownership);
    let spec = KeeperSpawnSpec {
        session_id: "exit-1".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf READY; read line".into(),
        ],
        env: Vec::new(),
        cwd: None,
        cols: 80,
        rows: 24,
        request_id: "exit-1-spawn".into(),
    };
    let (_record, mut rx) = runtime.spawn(&spec).expect("spawn");
    let mut seen = Vec::new();
    await_bytes(&mut rx, &mut seen, b"READY");
    let epoch = runtime.current_epoch("exit-1").expect("epoch");
    runtime
        .write_input("exit-1", b"\n")
        .expect("the line that ends the shell");

    // The sink drops only after the pump has retired the session, so the closed channel is the
    // signal that the retirement happened.
    let deadline = Instant::now() + WAIT;
    loop {
        match rx.try_recv() {
            Ok(item) => take(item, &mut seen),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                assert!(
                    Instant::now() < deadline,
                    "the exited pane's output never ended"
                );
                std::thread::yield_now();
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
        }
    }

    assert!(!runtime.owns("exit-1"), "an exited pane is still served");
    assert!(runtime.status("exit-1").is_none());
    assert!(!runtime.owned_sessions().iter().any(|id| id == "exit-1"));
    match runtime.host.replay_page("exit-1", epoch, 0) {
        Err(error) => assert!(keeper_reports_session_gone(&error), "{error:?}"),
        Ok(_) => panic!("the keeper still holds the exited pane and its log"),
    }
    // The record names the vault principal the receiver revokes; it goes after that.
    assert!(runtime.holds_ownership_of("exit-1"));
    assert!(runtime.forget_ended_session("exit-1"));
    assert!(!runtime.holds_ownership_of("exit-1"));
}

/// A stand-in keeper on `dir`'s socket: it grants the first `grants` `ACQUIRE_PTY`s and answers
/// every later verb under a request id nobody sent, which is how the late reply to a timed-out
/// call reaches the next one. Hands over a duplicate of its end of the connection once the
/// daemon connected, so a test can watch for the EOF that makes a real keeper take every PTY on
/// it back.
fn desyncing_keeper(
    dir: &Path,
    grants: usize,
) -> std::sync::mpsc::Receiver<std::os::unix::net::UnixStream> {
    use ferryx_ptykeeper::protocol::{self, Frame, Kind};
    use std::os::fd::AsRawFd;
    let listener =
        std::os::unix::net::UnixListener::bind(KeeperClient::socket_path(dir)).expect("bind");
    let (conn_tx, conn_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        conn_tx
            .send(stream.try_clone().expect("dup"))
            .expect("hand the connection over");
        let fd = stream.as_raw_fd();
        let hello = protocol::recv_frame(fd).expect("hello");
        let capabilities =
            serde_json::json!({ "capabilities": [ferryx_ptykeeper::CAPABILITY_FD_HANDOFF] });
        protocol::send_frame(
            fd,
            &Frame::new(Kind::HelloAck, hello.request_id, 0, capabilities),
        )
        .expect("hello ack");
        let mut held = Vec::new();
        while let Ok(request) = protocol::recv_frame(fd) {
            let reply = if request.kind == Kind::AcquirePty && held.len() < grants {
                grant_acquire(request, &mut held)
            } else {
                Frame::new(
                    request.kind,
                    "late-reply-to-a-timed-out-call",
                    request.frame_sequence,
                    serde_json::json!({}),
                )
            };
            if protocol::send_frame(fd, &reply).is_err() {
                break;
            }
        }
    });
    conn_rx
}

/// Grants one `ACQUIRE_PTY` with a fresh shared log and a socket standing in for the master;
/// `held` keeps the keeper's ends alive for as long as the stand-in serves.
fn grant_acquire(
    request: ferryx_ptykeeper::protocol::Frame,
    held: &mut Vec<(
        ferryx_ptykeeper::bytelog::ByteLog,
        std::os::unix::net::UnixStream,
    )>,
) -> ferryx_ptykeeper::protocol::Frame {
    use ferryx_ptykeeper::protocol::{Frame, Kind};
    use std::os::fd::OwnedFd;
    let mut log =
        ferryx_ptykeeper::bytelog::ByteLog::create(ferryx_ptykeeper::rawlog::MIN_CAPACITY)
            .expect("log");
    log.raw_mut()
        .release_writer()
        .expect("the daemon claims the writer role");
    let shared = log
        .raw()
        .shm_fd()
        .expect("shared log")
        .try_clone_to_owned()
        .expect("dup log");
    let (master, peer) = std::os::unix::net::UnixStream::pair().expect("master stand-in");
    let reply = Frame::new(
        Kind::AcquirePtyAck,
        request.request_id,
        request.frame_sequence,
        serde_json::json!({}),
    )
    .with_fds(vec![OwnedFd::from(master), shared]);
    held.push((log, peer));
    reply
}

/// A stand-in keeper on `dir`'s socket that grants every `ACQUIRE_PTY` and answers every
/// `RELEASE_PTY` as a real keeper does once `KILL` retired the session: `UNKNOWN_SESSION`, under
/// the request's own id. Hands over a duplicate of its end of the connection, like
/// [`desyncing_keeper`].
fn retiring_keeper(dir: &Path) -> std::sync::mpsc::Receiver<std::os::unix::net::UnixStream> {
    use ferryx_ptykeeper::protocol::{self, Frame, Kind};
    use std::os::fd::AsRawFd;
    let listener =
        std::os::unix::net::UnixListener::bind(KeeperClient::socket_path(dir)).expect("bind");
    let (conn_tx, conn_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        conn_tx
            .send(stream.try_clone().expect("dup"))
            .expect("hand the connection over");
        let fd = stream.as_raw_fd();
        let hello = protocol::recv_frame(fd).expect("hello");
        let capabilities =
            serde_json::json!({ "capabilities": [ferryx_ptykeeper::CAPABILITY_FD_HANDOFF] });
        protocol::send_frame(
            fd,
            &Frame::new(Kind::HelloAck, hello.request_id, 0, capabilities),
        )
        .expect("hello ack");
        let mut held = Vec::new();
        while let Ok(request) = protocol::recv_frame(fd) {
            let reply = if request.kind == Kind::AcquirePty {
                grant_acquire(request, &mut held)
            } else {
                let message = format!(
                    "session {} is not owned by this keeper",
                    request.payload["sessionId"].as_str().unwrap_or_default()
                );
                Frame::new(
                    Kind::Error,
                    request.request_id,
                    request.frame_sequence,
                    serde_json::json!({ "code": KEEPER_CODE_UNKNOWN_SESSION, "message": message }),
                )
            };
            if protocol::send_frame(fd, &reply).is_err() {
                break;
            }
        }
    });
    conn_rx
}

/// Whether the keeper end has seen the daemon close the connection, without consuming input.
fn keeper_saw_eof(stream: &std::os::unix::net::UnixStream, wait: Option<Duration>) -> bool {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    if let Some(wait) = wait {
        let mut ready = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(
            unsafe { libc::poll(&mut ready, 1, wait.as_millis() as i32) } > 0,
            "the connection never closed"
        );
    }
    let mut byte = 0u8;
    let n = unsafe {
        libc::recv(
            fd,
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0
}

fn stop_requested(handoff: &PtyHandoff) -> bool {
    let mut ready = libc::pollfd {
        fd: handoff.stop_fd().expect("stop channel"),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut ready, 1, 0) > 0 }
}

/// F2 M1: a broken handoff call must not close the connection while direct readers hold PTYs
/// on it, because the keeper takes every PTY on a closed connection back and starts reading them
/// itself. The readers are stopped first; the connection closes when the last one gave its PTY
/// back.
#[test]
fn a_desynced_acquire_keeps_the_connection_until_every_held_pty_is_given_back() {
    let dir = tempfile::tempdir().expect("runtime dir");
    let keeper = desyncing_keeper(dir.path(), 2);
    let handoff = PtyHandoff::new(dir.path());
    let first = handoff.acquire("held-1", 1).expect("first acquire");
    let keeper = keeper.recv_timeout(WAIT).expect("the handoff connected");
    let second = handoff.acquire("held-2", 1).expect("second acquire");
    assert!(
        handoff.acquire("third", 1).is_none(),
        "a late reply fails the acquire"
    );
    assert!(
        !keeper_saw_eof(&keeper, None),
        "the connection closed under two live direct readers"
    );
    assert!(
        stop_requested(&handoff),
        "every direct reader is told to give its PTY back"
    );
    handoff.release(first, false);
    assert!(
        !keeper_saw_eof(&keeper, None),
        "the connection closed under a live direct reader"
    );
    handoff.release(second, false);
    assert!(keeper_saw_eof(&keeper, Some(WAIT)));
    assert!(
        !stop_requested(&handoff),
        "readers acquire again, on a fresh connection"
    );
}

/// F2 M1: a `RELEASE_PTY` that failed leaves the stream desynchronised; the next call must not
/// be what closes the connection under the readers still holding PTYs on it.
#[test]
fn a_failed_release_never_lets_a_later_call_close_the_connection_under_live_readers() {
    let dir = tempfile::tempdir().expect("runtime dir");
    let keeper = desyncing_keeper(dir.path(), 2);
    let handoff = PtyHandoff::new(dir.path());
    let first = handoff.acquire("held-1", 1).expect("first acquire");
    let keeper = keeper.recv_timeout(WAIT).expect("the handoff connected");
    let second = handoff.acquire("held-2", 1).expect("second acquire");
    handoff.release(first, false);
    assert!(
        handoff.acquire("third", 1).is_none(),
        "no acquire on a desynchronised stream"
    );
    assert!(
        !keeper_saw_eof(&keeper, None),
        "the connection closed under a live direct reader"
    );
    assert!(
        stop_requested(&handoff),
        "the remaining reader is told to give its PTY back"
    );
    handoff.release(second, false);
    assert!(keeper_saw_eof(&keeper, Some(WAIT)));
}

/// Air 2026-12-14: closing a pane sends `KILL` while its direct reader still holds the PTY, so
/// the keeper answers that reader's `RELEASE_PTY` with `UNKNOWN_SESSION`. The answer is in step
/// with the call: it must neither stop the other direct readers nor close the connection they
/// hold their PTYs on.
#[test]
fn a_release_after_the_keeper_retired_the_session_keeps_the_connection_and_the_other_readers() {
    let dir = tempfile::tempdir().expect("runtime dir");
    let keeper = retiring_keeper(dir.path());
    let handoff = PtyHandoff::new(dir.path());
    let closed = handoff.acquire("closed-pane", 1).expect("first acquire");
    let keeper = keeper.recv_timeout(WAIT).expect("the handoff connected");
    let live = handoff.acquire("live-pane", 1).expect("second acquire");
    handoff.release(closed, false);
    assert!(
        !stop_requested(&handoff),
        "the live pane's reader is not told to give its PTY back"
    );
    assert!(
        !keeper_saw_eof(&keeper, None),
        "the connection closed under a live direct reader"
    );
    assert!(
        matches!(*handoff.client.lock(), HandoffConnection::Open(_)),
        "the connection is still in step and stays open"
    );
    let next = handoff
        .acquire("next-pane", 1)
        .expect("later acquires still use the connection");
    handoff.release(next, false);
    handoff.release(live, false);
    assert!(!stop_requested(&handoff));
    assert_eq!(*handoff.active.lock(), 0);
}
