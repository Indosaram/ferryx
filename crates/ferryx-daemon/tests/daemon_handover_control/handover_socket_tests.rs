use super::*;
use std::os::unix::net::UnixStream;

#[test]
fn test_authority_frame_roundtrip() {
    let (sender, receiver) = UnixStream::pair().expect("socketpair");
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let listener_path = temp_dir.path().join("canonical.sock");
    let listener = StdUnixListener::bind(&listener_path).expect("bind listener");

    let legacy_lock_path = temp_dir.path().join("daemon.lock");
    let legacy_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&legacy_lock_path)
        .expect("create legacy lock");
    let ret = unsafe { libc::flock(legacy_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(ret, 0, "flock legacy");

    let persistent_lock_path = temp_dir.path().join("persistent.lock");
    let persistent_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&persistent_lock_path)
        .expect("create persistent lock");
    let ret =
        unsafe { libc::flock(persistent_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(ret, 0, "flock persistent");

    let transfer_id = uuid::Uuid::new_v4().to_string();
    send_authority(
        &sender,
        &transfer_id,
        1,
        Some(listener.as_raw_fd()),
        legacy_file.as_raw_fd(),
        Some(persistent_file.as_raw_fd()),
    )
    .expect("send authority");

    let received = recv_authority(&receiver).expect("recv authority");
    assert!(received.canonical_listener.is_some());
    assert!(received.persistent_lock.is_some());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .expect("tokio rt");

    rt.block_on(async move {
        let adopted = adopt_validated_authority(received).expect("adopt authority");
        let tokio_listener = tokio::net::UnixListener::from_std(adopted.canonical_listener)
            .expect("listener adopted");

        let client =
            StdUnixStream::connect(&listener_path).expect("connect to adopted listener");
        let (server_stream, _) = tokio_listener
            .accept()
            .await
            .expect("accept on adopted listener");
        drop(client);
        drop(server_stream);
    });
}

#[test]
fn test_handover_listener_client_roundtrip() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    handover_listener_client_roundtrip_in(temp_dir.path());
}

/// A predecessor-shaped authority: five bound/locked runtime objects in one directory.
struct AuthorityFixture {
    dir: tempfile::TempDir,
    canonical: StdUnixListener,
    control: StdUnixListener,
    agent_state: StdUnixListener,
    legacy_lock: File,
    persistent_lock: File,
}

impl AuthorityFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = |name: &str| {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.path().join(name))
                .expect("lock file");
            assert_eq!(
                unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
            file
        };
        Self {
            canonical: StdUnixListener::bind(dir.path().join("daemon.sock")).unwrap(),
            control: StdUnixListener::bind(dir.path().join("control.sock")).unwrap(),
            agent_state: StdUnixListener::bind(dir.path().join("agent-state.sock")).unwrap(),
            legacy_lock: lock("daemon.lock"),
            persistent_lock: lock("persistent.lock"),
            dir,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn expected(&self) -> ExpectedAuthority {
        ExpectedAuthority {
            canonical_socket: self.path("daemon.sock"),
            legacy_lock: self.path("daemon.lock"),
            persistent_lock: Some(self.path("persistent.lock")),
            control_socket: Some(self.path("control.sock")),
            agent_state_socket: Some(self.path("agent-state.sock")),
        }
    }

    fn sources(&self) -> AuthoritySources {
        AuthoritySources {
            canonical_listener: Some(dup_for_authority(self.canonical.as_raw_fd()).unwrap()),
            legacy_lock: dup_for_authority(self.legacy_lock.as_raw_fd()).unwrap(),
            persistent_lock: Some(dup_for_authority(self.persistent_lock.as_raw_fd()).unwrap()),
            control_listener: Some(dup_for_authority(self.control.as_raw_fd()).unwrap()),
            agent_state_listener: Some(
                dup_for_authority(self.agent_state.as_raw_fd()).unwrap(),
            ),
        }
    }

    /// The probe-flock invariant: another process's non-blocking flock on either lock file
    /// fails, and the public socket path exists.
    fn assert_authority_held(&self, transition: &str) {
        for name in ["daemon.lock", "persistent.lock"] {
            assert!(
                lock_is_held_elsewhere(&self.path(name)).unwrap(),
                "{name} was free at {transition}"
            );
        }
        assert!(
            self.path("daemon.sock").exists(),
            "public socket vanished at {transition}"
        );
    }
}

/// Requests the authority over a real socketpair, with the predecessor side on a thread.
fn transfer(fixture: &AuthorityFixture) -> TransferredAuthority {
    let (candidate, predecessor) = UnixStream::pair().expect("socketpair");
    let sources = fixture.sources();
    let serving = std::thread::spawn(move || serve_authority_request(&predecessor, sources));
    let transfer_id = uuid::Uuid::new_v4().to_string();
    let authority = request_authority(&candidate, &transfer_id).expect("authority received");
    serving.join().unwrap().expect("authority served");
    authority
}

/// A pre-plan predecessor closes the handover stream before the candidate writes its
/// authority request: the write fails with EPIPE, which must read as "no authority" (the
/// legacy fallback), not as a failed transfer that aborts the handover.
#[test]
fn request_authority_to_a_predecessor_that_already_hung_up_falls_back() {
    let (candidate, predecessor) = UnixStream::pair().expect("socketpair");
    drop(predecessor);
    let transfer_id = uuid::Uuid::new_v4().to_string();
    let Err(error) = request_authority(&candidate, &transfer_id) else {
        panic!("a closed peer sent authority");
    };
    assert!(
        matches!(&error, HandoverSocketError::Wire(HandoverWireError::Io(err)) if err.kind() == io::ErrorKind::BrokenPipe),
        "expected EPIPE on the request write, got {error}"
    );
    assert!(predecessor_closed_without_authority(&error), "{error}");
}

/// The other timing: the predecessor reads the request, then closes without answering.
#[test]
fn request_authority_to_a_predecessor_that_closes_after_reading_falls_back() {
    let (candidate, predecessor) = UnixStream::pair().expect("socketpair");
    let peer = std::thread::spawn(move || {
        let _ = recv_frame(predecessor.as_raw_fd());
        drop(predecessor);
    });
    let transfer_id = uuid::Uuid::new_v4().to_string();
    let Err(error) = request_authority(&candidate, &transfer_id) else {
        panic!("a closed peer sent authority");
    };
    peer.join().unwrap();
    assert!(predecessor_closed_without_authority(&error), "{error}");
}

#[test]
fn hang_up_kinds_fall_back_and_protocol_errors_do_not() {
    for kind in [
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::UnexpectedEof,
    ] {
        assert!(predecessor_closed_without_authority(
            &HandoverSocketError::Wire(HandoverWireError::Io(io::Error::from(kind)))
        ));
        assert!(predecessor_closed_without_authority(
            &HandoverSocketError::Io(io::Error::from(kind))
        ));
    }
    assert!(predecessor_closed_without_authority(
        &HandoverSocketError::Wire(HandoverWireError::Closed)
    ));
    assert!(!predecessor_closed_without_authority(
        &HandoverSocketError::Wire(HandoverWireError::BadMagic)
    ));
    assert!(!predecessor_closed_without_authority(
        &HandoverSocketError::Wire(HandoverWireError::Io(io::Error::from(
            io::ErrorKind::PermissionDenied
        )))
    ));
    assert!(!predecessor_closed_without_authority(
        &HandoverSocketError::UnexpectedMessageKind(0x99)
    ));
}

#[test]
fn authority_transfer_carries_control_and_agent_state_listeners_after_the_base_fds() {
    let fixture = AuthorityFixture::new();
    let (sender, receiver) = UnixStream::pair().unwrap();
    let transfer_id = uuid::Uuid::new_v4().to_string();
    send_authority_sources(&sender, &transfer_id, 2, fixture.sources()).unwrap();
    let frame = recv_frame(receiver.as_raw_fd()).unwrap();
    let meta: AuthorityMetadata = serde_json::from_value(frame.payload).unwrap();
    assert_eq!(
        meta.fd_roles,
        [
            "canonical_listener",
            "legacy_lock",
            "persistent_lock",
            "control_listener",
            "agent_state_listener"
        ]
    );
    assert!(meta.has_control_listener && meta.has_agent_state_listener);
    assert_eq!(frame.fds.len(), 5);
}

#[test]
fn base_authority_metadata_serializes_without_the_appended_fields() {
    let base = AuthorityMetadata {
        has_canonical_listener: true,
        has_persistent_lock: true,
        fd_roles: vec![
            "canonical_listener".into(),
            "legacy_lock".into(),
            "persistent_lock".into(),
        ],
        has_control_listener: false,
        has_agent_state_listener: false,
    };
    let value = serde_json::to_value(&base).unwrap();
    assert!(value.get("has_control_listener").is_none());
    assert!(value.get("has_agent_state_listener").is_none());
    let back: AuthorityMetadata = serde_json::from_value(value).unwrap();
    assert!(!back.has_control_listener && !back.has_agent_state_listener);
}

#[test]
fn valid_authority_validates_and_adopts_without_any_lock_or_path_gap() {
    let fixture = AuthorityFixture::new();
    fixture.assert_authority_held("before transfer");
    let authority = transfer(&fixture);
    fixture.assert_authority_held("after the authority frame");
    validate_authority(&authority, &fixture.expected()).expect("valid authority");
    fixture.assert_authority_held("after validation");

    // Commit: the predecessor closes its copies without LOCK_UN.
    let AuthorityFixture {
        dir,
        canonical,
        control,
        agent_state,
        legacy_lock,
        persistent_lock,
    } = fixture;
    drop((
        canonical,
        control,
        agent_state,
        legacy_lock,
        persistent_lock,
    ));
    for name in ["daemon.lock", "persistent.lock"] {
        assert!(
            lock_is_held_elsewhere(&dir.path().join(name)).unwrap(),
            "{name} free after predecessor close"
        );
    }
    assert!(dir.path().join("daemon.sock").exists());

    let adopted = adopt_validated_authority(authority).expect("adopt");
    for name in ["daemon.lock", "persistent.lock"] {
        assert!(
            lock_is_held_elsewhere(&dir.path().join(name)).unwrap(),
            "{name} free after adoption"
        );
    }
    // The successor serves the very socket clients already know.
    let client = StdUnixStream::connect(dir.path().join("daemon.sock")).expect("connect");
    adopted.canonical_listener.set_nonblocking(false).unwrap();
    adopted
        .canonical_listener
        .accept()
        .expect("inherited listener accepts");
    drop(client);
    let control = adopted.control_listener.expect("control listener");
    assert_eq!(
        bound_socket_path(control.as_raw_fd()).unwrap(),
        dir.path().join("control.sock")
    );
    drop(adopted.lock_files);
    assert!(!lock_is_held_elsewhere(&dir.path().join("daemon.lock")).unwrap());
}

/// A lock file that the holder unlinked after taking its flock is still a valid authority.
///
/// The live case: a long-lived predecessor loses the directory entry for `daemon.lock`
/// (runtime prune, or a rename over the same name) while keeping the open description. The
/// descriptor is then the only record of ownership, so `validate_lock` must trust its own
/// `fstat` and its own successful relock instead of insisting the name still resolves.
#[test]
fn unlinked_lock_file_still_validates_when_the_descriptor_holds_the_lock() {
    let fixture = AuthorityFixture::new();
    let authority = transfer(&fixture);
    validate_authority(&authority, &fixture.expected()).expect("valid authority before unlink");

    // The holder unlinks its own name, exactly as the live predecessor did.
    std::fs::remove_file(fixture.path("daemon.lock")).expect("unlink daemon.lock");
    assert!(
        std::fs::metadata(fixture.path("daemon.lock")).is_err(),
        "the name must be gone for this test to mean anything"
    );

    validate_authority(&authority, &fixture.expected())
        .expect("an unlinked but still-flocked lock file is a valid authority");
}

/// The unlink tolerance must not become a bypass: a descriptor that does not hold the lock
/// is refused even when the name is gone.
#[test]
fn unlinked_lock_file_is_refused_for_a_foreign_descriptor() {
    let fixture = AuthorityFixture::new();

    // A second, independent open description over the same inode, not flocked.
    let foreign = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.path("daemon.lock"))
        .expect("open foreign lock");
    std::fs::remove_file(fixture.path("daemon.lock")).expect("unlink daemon.lock");

    let foreign_fd = dup_for_authority(foreign.as_raw_fd()).unwrap();
    let Err(error) = validate_lock("legacy_lock", &foreign_fd, &fixture.path("daemon.lock"))
    else {
        panic!("an unlocked descriptor passed validation just because the name was unlinked");
    };
    assert!(
        matches!(&error, HandoverSocketError::AdoptionFailed(message) if message.contains("does not hold the lock")),
        "expected the ownership proof to refuse it, got {error}"
    );
}

/// Sends an authority frame whose metadata declares every fd but which carries only
/// keep of them.
fn truncated_authority(
    fixture: &AuthorityFixture,
    keep: usize,
) -> Result<TransferredAuthority, HandoverSocketError> {
    let (sender, receiver) = UnixStream::pair().unwrap();
    let sources = fixture.sources();
    let fds: Vec<OwnedFd> = [
        sources.canonical_listener,
        Some(sources.legacy_lock),
        sources.persistent_lock,
        sources.control_listener,
        sources.agent_state_listener,
    ]
    .into_iter()
    .flatten()
    .take(keep)
    .collect();
    let meta = AuthorityMetadata {
        has_canonical_listener: true,
        has_persistent_lock: true,
        fd_roles: Vec::new(),
        has_control_listener: true,
        has_agent_state_listener: true,
    };
    let frame = HandoverFrame::new(
        KIND_AUTHORITY,
        uuid::Uuid::new_v4().to_string(),
        2,
        serde_json::to_value(meta).unwrap(),
    )
    .with_fds(fds);
    send_frame(sender.as_raw_fd(), &frame).unwrap();
    recv_authority(&receiver)
}

#[test]
fn authority_frame_missing_each_fd_kind_is_refused_and_the_predecessor_stays_owner() {
    let fixture = AuthorityFixture::new();
    for (keep, role) in [
        (0, "canonical_listener"),
        (1, "legacy_lock"),
        (2, "persistent_lock"),
        (3, "control_listener"),
        (4, "agent_state_listener"),
    ] {
        match truncated_authority(&fixture, keep) {
            Err(HandoverSocketError::MissingRequiredDescriptor(missing)) => {
                assert_eq!(missing, role)
            }
            Err(other) => panic!("{role}: unexpected error {other}"),
            Ok(_) => panic!("{role}: a frame without it was accepted"),
        }
        fixture.assert_authority_held(role);
    }
}

#[test]
fn listener_bound_to_another_path_is_refused() {
    let fixture = AuthorityFixture::new();
    let stray = StdUnixListener::bind(fixture.path("stray.sock")).unwrap();
    let mut authority = transfer(&fixture);
    authority.control_listener = Some(dup_for_authority(stray.as_raw_fd()).unwrap());
    let error = validate_authority(&authority, &fixture.expected()).unwrap_err();
    assert!(error.to_string().contains("control_listener"), "{error}");
    drop(authority);
    fixture.assert_authority_held("after the refused listener");
    assert!(StdUnixStream::connect(fixture.path("control.sock")).is_ok());
}

#[test]
fn lock_fd_that_holds_no_lock_is_refused() {
    let fixture = AuthorityFixture::new();
    let mut authority = transfer(&fixture);
    // A second open of the same file: right inode, but not the open file description
    // holding the lock.
    let unlocked: OwnedFd = std::fs::OpenOptions::new()
        .read(true)
        .open(fixture.path("daemon.lock"))
        .unwrap()
        .into();
    authority.legacy_lock = unlocked;
    let error = validate_authority(&authority, &fixture.expected()).unwrap_err();
    assert!(error.to_string().contains("legacy_lock"), "{error}");
    drop(authority);
    fixture.assert_authority_held("after the refused lock");
}

#[test]
fn lock_fd_for_an_unlocked_file_is_refused() {
    let fixture = AuthorityFixture::new();
    let mut authority = transfer(&fixture);
    let other = fixture.path("other.lock");
    std::fs::write(&other, b"").unwrap();
    authority.persistent_lock = Some(std::fs::File::open(&other).unwrap().into());
    assert!(validate_authority(&authority, &fixture.expected()).is_err());
    fixture.assert_authority_held("after the refused persistent lock");
}

fn handover_listener_client_roundtrip_in(dir: &Path) {
    let sock_path = dir.join("handover.sock");

    let listener = HandoverSocketListener::bind(&sock_path).expect("bind listener");
    let (client_stream, client_creds) =
        connect_handover_socket(&sock_path).expect("client connect");

    let (server_stream, server_creds) = listener.accept().expect("server accept");

    assert_eq!(client_creds.uid, unsafe { libc::getuid() });
    assert_eq!(server_creds.uid, unsafe { libc::getuid() });

    drop(client_stream);
    drop(server_stream);
    drop(listener);
    assert!(!sock_path.exists(), "socket file unlinked on drop");
}

/// The owner record must survive the frame round-trip exactly as the owner serialized it: it
/// is the only carrier of a transferred session's workspace ownership, and a successor refuses
/// a session whose record it cannot read.
#[test]
fn test_session_frame_carries_the_owner_record() {
    let (sender, receiver) = UnixStream::pair().expect("socketpair");
    let master: OwnedFd = File::open("/dev/null").expect("open /dev/null").into();
    let snapshot = ferryx_daemon::terminal::session::PtySessionSnapshot {
        session_id: "owner-record-session".into(),
        incarnation: Some("owner-record-incarnation".into()),
        pid: Some(4242),
        pgid: Some(4242),
        cols: 80,
        rows: 24,
        worktree_path: None,
        state: ferryx_daemon::terminal::PtySessionState::Running,
        hub_snapshot: None,
        suspension_receipt: None,
        vault_principal: Some("ferryx:ws-owner-record:owner-record-session".into()),
    };
    let owner = serde_json::json!({
        "clientRequestId": "req-owner-record",
        "workspaceId": "ws-owner-record",
    });
    let transfer_id = uuid::Uuid::new_v4().to_string();
    send_session(
        &sender,
        &transfer_id,
        1,
        ferryx_daemon::terminal::session::PtySessionExport::from_parts(snapshot, master),
        Some(owner.clone()),
    )
    .expect("send session frame");

    let (export, received) = recv_session_with_owner(&receiver)
        .expect("recv session frame")
        .expect("a session frame");
    assert_eq!(export.session_id, "owner-record-session");
    assert_eq!(
        export.snapshot().vault_principal.as_deref(),
        Some("ferryx:ws-owner-record:owner-record-session")
    );
    assert_eq!(
        export.incarnation.as_deref(),
        Some("owner-record-incarnation")
    );
    assert_eq!(received, Some(owner));
}

/// Regression test for handover-4: A full 512 KiB terminal output hub ring buffer must not be
/// serialized twice, which would push the JSON frame past HANDOVER_MAX_PAYLOAD_BYTES (4 MiB)
/// and fail with PayloadTooLarge.
#[test]
fn test_send_session_large_hub_snapshot_does_not_exceed_payload_limit() {
    use ferryx_daemon::terminal::output_hub::{OutputChunk, SessionHubSnapshot};

    let (sender, receiver) = UnixStream::pair().expect("socketpair");
    let master: OwnedFd = File::open("/dev/null").expect("open /dev/null").into();

    let chunk_size = 64 * 1024;
    let mut chunks = Vec::new();
    let chunk_data: Vec<u8> = (0..chunk_size).map(|i| (i % 256) as u8).collect();
    let chunk_arc: bytes::Bytes = chunk_data.into();
    for i in 1..=12 {
        chunks.push(OutputChunk {
            sequence: i,
            bytes: chunk_arc.clone(),
            metrics_read_unix_micros: None,
            replay_gap: None,
        });
    }

    let hub_snapshot = SessionHubSnapshot {
        capacity: 768 * 1024,
        chunks,
        next_sequence: 13,
        bracketed_paste_enabled: false,
        resize_ledger: Vec::new(),
        initial_size: None,
        replay_gap: None,
        gap_floor: 0,
        transport_owner: false,
        retained_state: None,
        screen_seed: None,
        history_incomplete: false,
    };

    let snapshot = ferryx_daemon::terminal::session::PtySessionSnapshot {
        session_id: "large-hub-session".into(),
        incarnation: Some("large-hub-incarnation".into()),
        pid: Some(5432),
        pgid: Some(5432),
        cols: 80,
        rows: 24,
        worktree_path: None,
        state: ferryx_daemon::terminal::PtySessionState::Running,
        hub_snapshot: Some(hub_snapshot),
        suspension_receipt: None,
        vault_principal: None,
    };

    let transfer_id = uuid::Uuid::new_v4().to_string();
    let export = ferryx_daemon::terminal::session::PtySessionExport::from_parts(snapshot, master);
    let sending = std::thread::spawn(move || {
        send_session(&sender, &transfer_id, 1, export, None)
            .expect("send_session with 768 KiB hub snapshot must succeed");
    });

    let (received_export, _) = recv_session_with_owner(&receiver)
        .expect("recv_session_with_owner")
        .expect("a session");
    sending.join().expect("sender thread");
    assert_eq!(received_export.session_id, "large-hub-session");
    let received_hub = received_export
        .snapshot()
        .hub_snapshot
        .expect("hub snapshot must be preserved");
    assert_eq!(received_hub.chunks.len(), 12);
    let total_bytes: usize = received_hub.chunks.iter().map(|c| c.bytes.len()).sum();
    assert_eq!(total_bytes, 768 * 1024);
}
