use super::*;

const REQUEST_ID: &str = "00000000-0000-4000-8000-000000000000";

fn frame(kind: KeeperKind, payload: Value) -> KeeperFrame {
    KeeperFrame::new(kind, REQUEST_ID, 9, payload)
}

/// The bytes this client writes are the keeper's pinned header, field for field, and they read
/// back as the frame that wrote them.
#[test]
fn header_matches_the_keepers_layout_and_round_trips() {
    let payload = json!({"sessionId": "s-1", "epoch": 2, "sequenceOffset": 128});
    let original = frame(KeeperKind::AttachAck, payload.clone());
    let bytes = original.encode();
    let text = payload.to_string();
    assert_eq!(&bytes[0..4], b"FXKP");
    assert_eq!(&bytes[4..6], &KEEPER_FRAMING_VERSION.to_be_bytes());
    assert_eq!(&bytes[6..8], &0x0051u16.to_be_bytes());
    assert_eq!(&bytes[8..12], &(text.len() as u32).to_be_bytes());
    assert_eq!(&bytes[12..48], REQUEST_ID.as_bytes());
    assert_eq!(&bytes[56..60], &[0u8; 4]);
    assert_eq!(KeeperFrame::decode(&bytes).expect("decode"), original);
}

#[test]
fn unknown_kind_is_a_protocol_error() {
    let mut bytes = frame(KeeperKind::Hello, json!({})).encode();
    bytes[6..8].copy_from_slice(&0x7fffu16.to_be_bytes());
    let message = match KeeperFrame::decode(&bytes).expect_err("unknown kind must be refused") {
        KeeperClientError::Protocol(message) => message,
        other => panic!("expected a protocol error, got {other}"),
    };
    assert!(message.contains("0x7fff"), "{message}");
}

#[test]
fn error_frame_decodes_into_a_refusal_that_keeps_the_wire_code() {
    let payload = json!({"code": "EPOCH_MISMATCH", "message": "epoch 2 is older than 5"});
    let decoded = KeeperFrame::decode(&frame(KeeperKind::Error, payload.clone()).encode());
    assert_eq!(decoded.expect("decode").kind, KeeperKind::Error);
    match refusal(&payload) {
        KeeperClientError::Refused { code, message, .. } => {
            assert_eq!(code, "EPOCH_MISMATCH");
            assert_eq!(message, "epoch 2 is older than 5");
        }
        other => panic!("expected a refusal, got {other}"),
    }
}

#[test]
fn gap_payload_yields_both_offsets() {
    let payload = json!({
        "requestedAfterSequence": 4,
        "availableFromSequence": 40,
        "retainedFromSequence": 40,
    });
    let gap = ReplayGap::from_value(&payload).expect("gap");
    assert_eq!(gap.requested_after_sequence, 4);
    assert_eq!(gap.available_from_sequence, 40);
    assert!(ReplayGap::from_value(&json!({"sessionId": "s-1"})).is_none());
}

#[test]
fn every_kind_maps_to_the_keepers_pinned_discriminant() {
    let table: &[(u16, KeeperKind)] = &[
        (0x0001, KeeperKind::Hello),
        (0x0002, KeeperKind::HelloAck),
        (0x0010, KeeperKind::Spawn),
        (0x0011, KeeperKind::SpawnAck),
        (0x0020, KeeperKind::Write),
        (0x0030, KeeperKind::Resize),
        (0x0031, KeeperKind::Signal),
        (0x0040, KeeperKind::Kill),
        (0x0050, KeeperKind::Attach),
        (0x0051, KeeperKind::AttachAck),
        (0x0052, KeeperKind::Output),
        (0x0053, KeeperKind::Head),
        (0x0054, KeeperKind::HeadAck),
        (0x0060, KeeperKind::Replay),
        (0x0061, KeeperKind::ReplayChunk),
        (0x0062, KeeperKind::ReplayEnd),
        (0x0063, KeeperKind::ReplayGapEvent),
        (0x0070, KeeperKind::OwnershipQuery),
        (0x0071, KeeperKind::OwnershipList),
        (0x0080, KeeperKind::CheckpointInstall),
        (0x0081, KeeperKind::CheckpointChunk),
        (0x0082, KeeperKind::CheckpointCommit),
        (0x0083, KeeperKind::CheckpointAck),
        (0x0084, KeeperKind::CheckpointQuery),
        (0x0085, KeeperKind::CheckpointFetch),
        (0x0086, KeeperKind::CheckpointFetchChunk),
        (0x0087, KeeperKind::CheckpointFetchEnd),
        (0x0090, KeeperKind::Detach),
        (0x00f0, KeeperKind::Error),
        (0x00f1, KeeperKind::Shutdown),
    ];
    for &(raw, kind) in table {
        assert_eq!(kind.as_u16(), raw, "{kind:?}");
        assert_eq!(KeeperKind::from_u16(raw), Some(kind), "{raw:#06x}");
        let decoded = KeeperFrame::decode(&frame(kind, json!({})).encode()).expect("decode");
        assert_eq!(decoded.kind, kind);
    }
    assert_eq!(KeeperKind::from_u16(0x0088), None);
}

#[test]
fn checkpoint_fetch_frames_decode_into_bytes_and_progress() {
    let chunk = frame(
        KeeperKind::CheckpointFetchChunk,
        json!({
            "sessionId": "s-1", "checkpointId": "cp-1", "sequenceOffset": 4096,
            "totalBytes": 8, "fromByte": 0, "chunkIndex": 0,
            "data": base64_encode(&[0x00, 0xff, 0x10, 0x20]),
        }),
    );
    let chunk = KeeperFrame::decode(&chunk.encode()).expect("chunk decodes");
    assert_eq!(chunk.kind, KeeperKind::CheckpointFetchChunk);
    assert_eq!(chunk.request_id, REQUEST_ID);
    assert_eq!(
        decode_base64_bytes(&str_of(&chunk.payload, "data")),
        vec![0x00, 0xff, 0x10, 0x20]
    );
    assert_eq!(u64_of(&chunk.payload, "fromByte"), 0);
    assert_eq!(u32_of(&chunk.payload, "chunkIndex"), 0);
    assert_eq!(u64_of(&chunk.payload, "sequenceOffset"), 4096);

    let end = frame(
        KeeperKind::CheckpointFetchEnd,
        json!({
            "sessionId": "s-1", "checkpointId": "cp-1", "sequenceOffset": 4096,
            "totalBytes": 8, "fromByte": 0, "nextByte": 8, "complete": true,
        }),
    );
    let end = KeeperFrame::decode(&end.encode()).expect("end decodes");
    assert_eq!(end.kind, KeeperKind::CheckpointFetchEnd);
    assert_eq!(u64_of(&end.payload, "nextByte"), 8);
    assert_eq!(opt_bool_of(&end.payload, "complete"), Some(true));

    let short = json!({ "nextByte": 4, "complete": false });
    assert_eq!(opt_bool_of(&short, "complete"), Some(false));
    assert!(u64_of(&short, "nextByte") < u64_of(&end.payload, "totalBytes"));
}

#[test]
fn capabilities_come_from_the_hello_ack_and_absence_negotiates_legacy() {
    let advertised = json!({
        "protocolMajor": KEEPER_PROTOCOL_MAJOR,
        "protocolMinor": 0,
        "capabilities": [KEEPER_CAPABILITY_EPOCH_FENCED_CHECKPOINT, "unknown-additive-v9"],
    });
    assert!(capabilities_of(&advertised)
        .iter()
        .any(|entry| entry.as_str() == KEEPER_CAPABILITY_EPOCH_FENCED_CHECKPOINT));
    let legacy = json!({"protocolMajor": KEEPER_PROTOCOL_MAJOR, "protocolMinor": 0});
    assert!(capabilities_of(&legacy).is_empty());
    assert_eq!(
        capabilities_of(&json!({"capabilities": ["a", 7, null]})),
        vec!["a".to_string()],
    );
}

#[test]
fn fenced_head_and_replay_carry_the_epoch_and_unfenced_ones_do_not() {
    let replay = replay_body("s-1", Some(7), 128);
    assert_eq!(replay["sessionId"], "s-1");
    assert_eq!(replay["epoch"], json!(7));
    assert_eq!(replay["fromSequence"], json!(128));
    assert!(replay_body("s-1", None, 128).get("epoch").is_none());

    let head = head_body("s-1", Some(7));
    assert_eq!(head["sessionId"], "s-1");
    assert_eq!(head["epoch"], json!(7));
    assert!(head_body("s-1", None).get("epoch").is_none());

    let encoded = KeeperFrame::new(KeeperKind::Head, REQUEST_ID, 9, head).encode();
    let decoded = KeeperFrame::decode(&encoded).expect("decode");
    assert_eq!(decoded.kind, KeeperKind::Head);
    assert_eq!(u64_of(&decoded.payload, "epoch"), 7);
}

#[test]
fn a_fetch_page_bound_to_another_checkpoint_is_refused() {
    let mut total = None;
    let good = json!({"checkpointId": "cp-1", "sequenceOffset": 4096, "totalBytes": 8});
    assert!(check_fetched_identity(&good, "cp-1", 4096, &mut total).is_ok());
    assert_eq!(total, Some(8));

    let other_id = json!({"checkpointId": "cp-2", "sequenceOffset": 4096, "totalBytes": 8});
    assert!(check_fetched_identity(&other_id, "cp-1", 4096, &mut total).is_err());

    let other_offset = json!({"checkpointId": "cp-1", "sequenceOffset": 8192, "totalBytes": 8});
    assert!(check_fetched_identity(&other_offset, "cp-1", 4096, &mut total).is_err());

    let replaced = json!({"checkpointId": "cp-1", "sequenceOffset": 4096, "totalBytes": 9});
    assert!(check_fetched_identity(&replaced, "cp-1", 4096, &mut total).is_err());
    assert_eq!(total, Some(8));
}

/// The daemon's keeper footprint is bounded by the pool, not by its session count: a pool of
/// `capacity` admits exactly that many concurrent permits however many sessions ask at once, and
/// an admission that cannot be granted is a transient failure instead of a connection the keeper
/// would refuse with `TOO_MANY_CONNECTIONS`.
///
/// Driven on admission alone, with no socket: every connection this pool opens is opened while a
/// permit is held, so admission is the whole bound and needs no keeper process to observe.
#[test]
fn the_pool_admits_only_its_capacity_and_refuses_the_rest_as_transient() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let dir = tempfile::tempdir().expect("temp dir");
    // One permit, and a short admission wait: the refusal is the assertion, not the wait for it.
    let pool = Arc::new(KeeperConnectionPool::with_capacity_and_wait(
        dir.path(),
        1,
        Duration::from_millis(50),
    ));
    assert_eq!(pool.capacity(), 1);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let live = Arc::new(AtomicUsize::new(0));

    // A holder that keeps its permit until released, as a slow verb does.
    let holder = {
        let pool = Arc::clone(&pool);
        let live = Arc::clone(&live);
        std::thread::spawn(move || {
            pool.with_permit(|| {
                live.fetch_add(1, Ordering::SeqCst);
                entered_tx.send(()).expect("report entry");
                release_rx.recv().expect("wait for release");
                live.fetch_sub(1, Ordering::SeqCst);
            })
            .expect("the holder's permit");
            // Only after `with_permit` returned is the permit actually back, so this signal is
            // what the reuse assertion below waits on instead of a duration.
            done_tx.send(()).expect("report release");
        })
    };
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the permit is taken");
    assert_eq!(live.load(Ordering::SeqCst), 1);

    // The pool is at capacity, so the next caller is not admitted: it fails as transient rather
    // than growing the footprint past the capacity, which is the keeper's `TOO_MANY_CONNECTIONS`
    // refusal answered where it can still be answered.
    let refused = pool
        .with_permit(|| ())
        .expect_err("a pool at capacity must not admit another caller");
    assert!(
        matches!(refused, KeeperClientError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut),
        "expected a timed-out admission, got {refused:?}"
    );
    assert_eq!(
        live.load(Ordering::SeqCst),
        1,
        "no second caller was ever admitted"
    );

    // A returned permit is reusable with no further waiting.
    release_tx.send(()).expect("release the holder");
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the holder released its permit");
    pool.with_permit(|| ()).expect("a freed permit is reusable");
    holder.join().expect("holder thread");
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

/// One connection carries one verb and goes back to the pool: the attach this daemon issues asks
/// for **no** live output.
///
/// That flag is the whole difference between a bounded footprint and a socket per session. The
/// keeper arms a connection as a session's output tap only when `liveOutput` is true, and a tap
/// holds its connection for the session's life -- so a daemon serving sixty sessions would hold
/// sixty sockets against a keeper that admits eight. Output is read with `REPLAY` polls instead.
#[cfg(unix)]
#[test]
fn the_daemon_attach_asks_for_no_live_tap() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind keeper socket");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("the client connects");
        let mut seen = Vec::new();
        for _ in 0..2 {
            let mut header = [0u8; KEEPER_HEADER_BYTES];
            stream.read_exact(&mut header).expect("frame header");
            let payload_len =
                u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
            let mut bytes = vec![0u8; KEEPER_HEADER_BYTES + payload_len];
            bytes[..KEEPER_HEADER_BYTES].copy_from_slice(&header);
            stream
                .read_exact(&mut bytes[KEEPER_HEADER_BYTES..])
                .expect("frame payload");
            let request = KeeperFrame::decode(&bytes).expect("the client sends valid frames");
            let reply = match request.kind {
                KeeperKind::Hello => KeeperFrame::new(
                    KeeperKind::HelloAck,
                    request.request_id.clone(),
                    request.frame_sequence,
                    json!({
                        "protocolMajor": KEEPER_PROTOCOL_MAJOR,
                        "protocolMinor": 0,
                        "keeperVersion": "test",
                        "pid": std::process::id(),
                    }),
                ),
                _ => KeeperFrame::new(
                    KeeperKind::AttachAck,
                    request.request_id.clone(),
                    request.frame_sequence,
                    json!({
                        "sessionId": "s-1",
                        "epoch": 2,
                        // An inline ack whose page ends exactly at the head: `afterSequence`
                        // 0 plus these five bytes.
                        "sequenceOffset": 5,
                        "dataChunked": false,
                        "data": base64_encode(b"hello"),
                        "liveOutput": false,
                    }),
                ),
            };
            stream.write_all(&reply.encode()).expect("reply written");
            seen.push(request);
        }
        seen
    });

    let mut client = KeeperClient::connect(dir.path()).expect("handshake");
    let (reply, replayed, delivered) = client
        .attach_recovering("s-1", 2, 0)
        .expect("attach is answered");
    assert_eq!(reply.session_id, "s-1");
    assert_eq!(replayed.as_slice(), b"hello");
    assert_eq!(delivered, 5, "the page ends where its own bytes end");

    let requests = server.join().expect("fake keeper");
    let attach = requests
        .iter()
        .find(|request| request.kind == KeeperKind::Attach)
        .expect("the client attached");
    assert_eq!(
        attach.payload.get("liveOutput"),
        Some(&Value::Bool(false)),
        "a tap would pin this connection to the session's life: output must be polled"
    );
    assert_eq!(attach.payload.get("chunked"), Some(&Value::Bool(true)));
}

/// A page that stops short of the head must report where its own bytes end, not the head.
///
/// The keeper copies at most one page (512 KiB) of the retained suffix, so an `ATTACH_ACK` for a
/// longer backlog is a prefix of it: `data.len()` is shorter than `sequenceOffset - after`. Taking
/// the ack's `sequenceOffset` as the delivered offset then skips every byte between the page's end
/// and the head -- and `start_pump` polls from there, so that range is never read at all. This is
/// the no-gap case's failure: a 720 KiB history arrived as its first 512 KiB, so `READY:` near the
/// head never reached the hub.
#[cfg(unix)]
#[test]
fn an_inline_page_shorter_than_the_head_reports_its_own_end() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join(KEEPER_SOCKET_NAME);
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind keeper socket");
    let page = b"first page";
    let head = 900u64;
    let server = std::thread::spawn({
        let page = page.to_vec();
        move || {
            let (mut stream, _) = listener.accept().expect("the client connects");
            for _ in 0..2 {
                let mut header = [0u8; KEEPER_HEADER_BYTES];
                stream.read_exact(&mut header).expect("frame header");
                let payload_len =
                    u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
                let mut bytes = vec![0u8; KEEPER_HEADER_BYTES + payload_len];
                bytes[..KEEPER_HEADER_BYTES].copy_from_slice(&header);
                stream
                    .read_exact(&mut bytes[KEEPER_HEADER_BYTES..])
                    .expect("frame payload");
                let request = KeeperFrame::decode(&bytes).expect("valid frames");
                let reply = match request.kind {
                    KeeperKind::Hello => KeeperFrame::new(
                        KeeperKind::HelloAck,
                        request.request_id.clone(),
                        request.frame_sequence,
                        json!({
                            "protocolMajor": KEEPER_PROTOCOL_MAJOR,
                            "protocolMinor": 0,
                            "keeperVersion": "test",
                            "pid": std::process::id(),
                        }),
                    ),
                    _ => KeeperFrame::new(
                        KeeperKind::AttachAck,
                        request.request_id.clone(),
                        request.frame_sequence,
                        json!({
                            "sessionId": "s-1",
                            "epoch": 2,
                            // The head is far past this page: the suffix overflowed the page cap.
                            "sequenceOffset": head,
                            "dataChunked": false,
                            "data": base64_encode(&page),
                            "liveOutput": false,
                        }),
                    ),
                };
                stream.write_all(&reply.encode()).expect("reply written");
            }
        }
    });

    let mut client = KeeperClient::connect(dir.path()).expect("handshake");
    let (_reply, replayed, delivered) = client
        .attach_recovering("s-1", 2, 100)
        .expect("attach is answered");
    assert_eq!(
        replayed.as_slice(),
        &page[..],
        "the page's bytes are delivered as they arrived"
    );
    assert_eq!(
        delivered,
        100 + page.len() as u64,
        "the cursor resumes at the page's end, so the range up to the head is still polled"
    );
    assert!(
        delivered < head,
        "resuming at the head would skip {head} - {delivered} undelivered bytes"
    );
    server.join().expect("fake keeper");
}

#[test]
fn a_gap_resets_the_resume_cursor_and_a_complete_run_uses_its_head() {
    let complete = ReplayReply {
        chunks: vec![(0, base64_encode(b"abc"))],
        end_sequence: 3,
        more: false,
        gap: None,
    };
    assert_eq!(complete.resume_offset(), 3);

    let gap = ReplayReply {
        chunks: Vec::new(),
        end_sequence: 40,
        more: false,
        gap: Some(ReplayGap {
            requested_after_sequence: 4,
            available_from_sequence: 40,
        }),
    };
    assert_eq!(gap.resume_offset(), 40);
}

#[test]
fn refusals_are_classified_by_the_wire_code() {
    let epoch = KeeperClientError::Refused {
        code: "EPOCH_MISMATCH".to_string(),
        message: "epoch 2 is older than 5".to_string(),
        offset: None,
    };
    assert!(epoch.is_epoch_mismatch());
    assert!(!epoch.is_stale_checkpoint());
    assert_eq!(epoch.wire_code(), Some("EPOCH_MISMATCH"));

    let stale = KeeperClientError::Refused {
        code: "STALE_CHECKPOINT".to_string(),
        message: "cp-1 at 4096 is not the committed one".to_string(),
        offset: None,
    };
    assert!(stale.is_stale_checkpoint());
    assert!(!stale.is_epoch_mismatch());

    assert_eq!(protocol_error("bad frame").wire_code(), None);
}

#[test]
fn stale_refusal_proves_commit_only_with_an_authoritative_offset() {
    let error = |code, offset| refusal(&json!({"code": code, "offset": offset}));
    assert_eq!(
        error("STALE_CHECKPOINT", 100).already_committed_offset(100),
        Some(100)
    );
    assert_eq!(
        error("STALE_CHECKPOINT", 120).already_committed_offset(100),
        Some(120)
    );
    assert_eq!(
        error("STALE_CHECKPOINT", 99).already_committed_offset(100),
        None
    );
    assert_eq!(error("BUSY", 120).already_committed_offset(100), None);
    assert_eq!(
        refusal(&json!({"code": "STALE_CHECKPOINT"})).already_committed_offset(100),
        None
    );
}

fn client_with(capabilities: &[&str]) -> KeeperClient {
    let (stream, _peer) = UnixStream::pair().expect("socket pair");
    KeeperClient {
        stream,
        next_sequence: 0,
        capabilities: capabilities
            .iter()
            .map(|entry| (*entry).to_string())
            .collect(),
    }
}

#[test]
fn an_epoch_fencing_keeper_refuses_the_epoch_less_verbs_locally() {
    let fenced = client_with(&[KEEPER_CAPABILITY_EPOCH_FENCED_CHECKPOINT]);
    assert!(fenced.supports(KEEPER_CAPABILITY_EPOCH_FENCED_CHECKPOINT));
    for error in [
        fenced
            .refuse_unfenced("HEAD")
            .expect_err("fenced keeper refuses HEAD"),
        fenced
            .refuse_unfenced("REPLAY")
            .expect_err("fenced keeper refuses REPLAY"),
    ] {
        assert!(!error.is_epoch_mismatch());
        assert_eq!(error.wire_code(), None);
        match error {
            KeeperClientError::Protocol(detail) => assert!(
                detail.contains(KEEPER_CAPABILITY_EPOCH_FENCED_CHECKPOINT),
                "{detail}",
            ),
            other => panic!("expected a protocol error, got {other}"),
        }
    }

    let legacy = client_with(&[]);
    assert!(!legacy.supports(KEEPER_CAPABILITY_EPOCH_FENCED_CHECKPOINT));
    assert!(legacy.refuse_unfenced("HEAD").is_ok());
    assert!(legacy.refuse_unfenced("REPLAY").is_ok());
}
