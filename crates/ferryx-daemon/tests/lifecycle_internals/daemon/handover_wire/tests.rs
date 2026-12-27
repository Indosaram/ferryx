use super::*;
use std::fs::File;
use std::os::unix::net::UnixStream;

fn socketpair() -> (UnixStream, UnixStream) {
    UnixStream::pair().expect("socketpair")
}

fn dev_null_fds(count: usize) -> Vec<OwnedFd> {
    (0..count)
        .map(|_| File::open("/dev/null").expect("open /dev/null").into())
        .collect()
}

fn sample_frame(fds: Vec<OwnedFd>) -> HandoverFrame {
    HandoverFrame::new(
        7,
        uuid::Uuid::new_v4().to_string(),
        42,
        serde_json::json!({"session": "abc", "sequence": 7, "nested": {"ok": true}}),
    )
    .with_fds(fds)
}

fn is_cloexec(fd: RawFd) -> bool {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    flags >= 0 && flags & libc::FD_CLOEXEC != 0
}

#[test]
fn roundtrip_zero_fds() {
    let (sender, receiver) = socketpair();
    let frame = sample_frame(Vec::new());
    send_frame(sender.as_raw_fd(), &frame).expect("send");
    let got = recv_frame(receiver.as_raw_fd()).expect("recv");
    assert_eq!(got.kind, frame.kind);
    assert_eq!(got.transfer_id, frame.transfer_id);
    assert_eq!(got.frame_sequence, frame.frame_sequence);
    assert_eq!(got.payload, frame.payload);
    assert!(got.fds.is_empty());
}

#[test]
fn roundtrip_with_fds() {
    for count in [2usize, 5usize] {
        let (sender, receiver) = socketpair();
        let frame = sample_frame(dev_null_fds(count));
        send_frame(sender.as_raw_fd(), &frame).expect("send");
        let got = recv_frame(receiver.as_raw_fd()).expect("recv");
        assert_eq!(got.fds.len(), count);
        for fd in &got.fds {
            assert!(is_cloexec(fd.as_raw_fd()), "FD_CLOEXEC must be set");
        }
    }
}

#[test]
fn truncated_control_is_rejected() {
    let (sender, receiver) = socketpair();
    let frame = sample_frame(dev_null_fds(2));
    send_frame(sender.as_raw_fd(), &frame).expect("send");
    let mut header = [0u8; HANDOVER_HEADER_BYTES];
    // Size the control buffer for zero descriptors, not one. `CMSG_SPACE(sizeof(RawFd))` is
    // not a one-descriptor buffer on Linux: CMSG_ALIGN rounds it so CMSG_SPACE(1 fd) ==
    // CMSG_SPACE(2 fds) == 24 bytes, a two-descriptor frame fits without MSG_CTRUNC, and
    // the truncation path is never entered. Zero descriptors stays below the sender's
    // CMSG_LEN(2 fds) on both Linux (16 < 24) and macOS (12 < 20).
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(0) } as usize];
    let mut received: Vec<OwnedFd> = Vec::new();
    let error = unsafe {
        recv_header_with_control_capacity(
            receiver.as_raw_fd(),
            &mut header,
            control.as_mut_ptr() as *mut libc::c_void,
            control.len(),
            &mut received,
        )
    }
    .expect_err("must detect truncation");
    assert!(matches!(error, HandoverWireError::TruncatedControl));
    assert!(received.is_empty());
}

#[test]
fn fd_count_mismatch_is_rejected() {
    let (sender, receiver) = socketpair();
    let frame = sample_frame(dev_null_fds(1));
    let payload = serde_json::to_vec(&frame.payload).expect("payload");
    let header = encode_header(
        frame.kind,
        &frame.transfer_id,
        frame.frame_sequence,
        2,
        0,
        payload.len() as u32,
    )
    .expect("header");
    let fd_values: Vec<RawFd> = frame.fds.iter().map(AsRawFd::as_raw_fd).collect();
    unsafe { send_raw_with_fds(sender.as_raw_fd(), &header, &payload, &fd_values) }.expect("send");
    let error = recv_frame(receiver.as_raw_fd()).expect_err("mismatch");
    assert!(matches!(
        error,
        HandoverWireError::FdCountMismatch {
            declared: 2,
            actual: 1
        }
    ));
}

#[test]
fn oversize_payload_is_rejected() {
    let (sender, receiver) = socketpair();
    let header = encode_header(
        1,
        &uuid::Uuid::new_v4().to_string(),
        1,
        0,
        0,
        HANDOVER_MAX_PAYLOAD_BYTES + 1,
    )
    .expect("header");
    let raw = unsafe {
        libc::write(
            sender.as_raw_fd(),
            header.as_ptr() as *const libc::c_void,
            header.len(),
        )
    };
    assert_eq!(raw as usize, header.len());
    let error = recv_frame(receiver.as_raw_fd()).expect_err("oversize");
    assert!(matches!(error, HandoverWireError::PayloadTooLarge(_)));
}

#[test]
fn reserved_flags_are_rejected() {
    let (sender, receiver) = socketpair();
    let frame = sample_frame(Vec::new());
    let payload = serde_json::to_vec(&frame.payload).expect("payload");
    let header = encode_header(
        frame.kind,
        &frame.transfer_id,
        frame.frame_sequence,
        0,
        0x1,
        payload.len() as u32,
    )
    .expect("header");
    unsafe { send_raw_with_fds(sender.as_raw_fd(), &header, &payload, &[]) }.expect("send");
    let error = recv_frame(receiver.as_raw_fd()).expect_err("reserved flags");
    assert!(matches!(error, HandoverWireError::ReservedFlags(0x1)));
}

#[test]
fn bad_transfer_id_is_rejected_on_decode() {
    let (_sender, receiver) = socketpair();
    let payload = serde_json::to_vec(&serde_json::json!({"x": 1})).expect("payload");
    let header = encode_header(1, "short", 0, 0, 0, payload.len() as u32)
        .expect_err("encode must reject short ids");
    let _ = header;
    let mut doctored = [b'a'; 36];
    doctored[0] = 0x01;
    let header = encode_header(
        1,
        std::str::from_utf8(&doctored).unwrap(),
        0,
        0,
        0,
        payload.len() as u32,
    );
    assert!(matches!(header, Err(HandoverWireError::BadTransferId(_))));
    let ok = encode_header(
        1,
        &uuid::Uuid::new_v4().to_string(),
        0,
        0,
        0,
        payload.len() as u32,
    )
    .expect("valid id");
    let _ = ok;
    drop(receiver);
}

#[test]
fn closed_peer_yields_closed_error() {
    let (sender, receiver) = socketpair();
    drop(sender);
    let error = recv_frame(receiver.as_raw_fd()).expect_err("closed");
    assert!(matches!(error, HandoverWireError::Closed));
}

const HANDOVER_V1_FIXTURE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../src-tauri/tests/fixtures/handover-v1.json"
));

fn handover_v1_fixture() -> Value {
    serde_json::from_str(HANDOVER_V1_FIXTURE).expect("handover-v1 fixture is valid JSON")
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex digit pair"))
        .collect()
}

/// handover-v1 freeze: every frame kind and the base authority fd order encode to exactly the
/// pinned header bytes and payload length, and decode back to the same values.
#[test]
fn handover_v1_fixture_round_trips_value_for_value() {
    use crate::daemon::handover_socket::{
        AuthorityMetadata, SessionTransferMetadata, KIND_AUTHORITY, KIND_AUTHORITY_ACK,
        KIND_SESSION, KIND_SESSION_ACK, KIND_TRANSFER_DONE,
    };
    let fixture = handover_v1_fixture();
    assert_eq!(fixture["framing_version"], HANDOVER_FRAMING_VERSION);
    assert_eq!(fixture["header_bytes"], HANDOVER_HEADER_BYTES);
    let transfer_id = fixture["transfer_id"].as_str().expect("transfer id");
    let mut kinds = Vec::new();
    for frame in fixture["frames"].as_array().expect("frames") {
        let kind = frame["kind"].as_u64().expect("kind") as u16;
        let sequence = frame["frame_sequence"].as_u64().expect("sequence");
        let fd_count = frame["fd_roles"].as_array().expect("fd roles").len() as u16;
        let payload = serde_json::to_vec(&frame["payload"]).expect("payload");
        assert_eq!(
            payload.len() as u64,
            frame["payload_len"].as_u64().unwrap(),
            "{frame}"
        );
        let header = encode_header(
            kind,
            transfer_id,
            sequence,
            fd_count,
            0,
            payload.len() as u32,
        )
        .expect("encode header");
        let pinned = hex_bytes(frame["header_hex"].as_str().expect("header hex"));
        assert_eq!(
            header.as_slice(),
            pinned.as_slice(),
            "header of {}",
            frame["name"]
        );
        assert_eq!(
            decode_header(&header).expect("decode header"),
            (
                kind,
                transfer_id.to_string(),
                sequence,
                fd_count,
                0,
                payload.len() as u32
            )
        );
        match kind {
            KIND_SESSION => {
                let meta: SessionTransferMetadata =
                    serde_json::from_value(frame["payload"].clone()).expect("session payload");
                assert_eq!(serde_json::to_value(&meta).unwrap(), frame["payload"]);
            }
            KIND_AUTHORITY => {
                let meta: AuthorityMetadata =
                    serde_json::from_value(frame["payload"].clone()).expect("authority payload");
                assert_eq!(serde_json::to_value(&meta).unwrap(), frame["payload"]);
                // Base fd order; todo 8 may only append roles after these.
                assert_eq!(
                    meta.fd_roles,
                    ["canonical_listener", "legacy_lock", "persistent_lock"]
                );
                assert_eq!(
                    meta.fd_roles,
                    frame["fd_roles"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|role| role.as_str().unwrap().to_string())
                        .collect::<Vec<_>>()
                );
            }
            KIND_SESSION_ACK | KIND_TRANSFER_DONE | KIND_AUTHORITY_ACK => {
                assert_eq!(frame["payload"], Value::Null);
            }
            other => panic!("fixture frame kind {other:#x} is not a handover-v1 kind"),
        }
        kinds.push(kind);
    }
    for kind in [
        KIND_SESSION,
        KIND_SESSION_ACK,
        KIND_TRANSFER_DONE,
        KIND_AUTHORITY,
        KIND_AUTHORITY_ACK,
    ] {
        assert!(kinds.contains(&kind), "fixture covers kind {kind:#x}");
    }
}

/// A pinned copy of every handover-v1 frame (header bytes from the fixture, not from the
/// current encoder) is accepted by the current decoder with its descriptors.
#[test]
fn handover_v1_pinned_frames_decode_with_current_decoder() {
    let fixture = handover_v1_fixture();
    for frame in fixture["frames"].as_array().expect("frames") {
        let (sender, receiver) = socketpair();
        let header: [u8; HANDOVER_HEADER_BYTES] = hex_bytes(frame["header_hex"].as_str().unwrap())
            .try_into()
            .expect("60-byte pinned header");
        let payload = serde_json::to_vec(&frame["payload"]).expect("payload");
        let fd_count = frame["fd_roles"].as_array().unwrap().len();
        let fds = dev_null_fds(fd_count);
        let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        unsafe { send_raw_with_fds(sender.as_raw_fd(), &header, &payload, &raw) }
            .expect("send pinned");
        let got = recv_frame(receiver.as_raw_fd()).expect("current decoder accepts pinned frame");
        assert_eq!(u64::from(got.kind), frame["kind"].as_u64().unwrap());
        assert_eq!(got.transfer_id, fixture["transfer_id"].as_str().unwrap());
        assert_eq!(
            got.frame_sequence,
            frame["frame_sequence"].as_u64().unwrap()
        );
        assert_eq!(got.payload, frame["payload"]);
        assert_eq!(got.fds.len(), fd_count);
    }
}

#[test]
fn peer_credentials_match_self() {
    let (sender, _receiver) = socketpair();
    let creds = peer_credentials(sender.as_raw_fd()).expect("credentials");
    assert_eq!(creds.uid, unsafe { libc::getuid() });
    assert_eq!(creds.gid, unsafe { libc::getgid() });
}

unsafe fn send_fragment_with_fds(fd: RawFd, fragment: &[u8], fds: &[RawFd]) {
    let mut iov: [libc::iovec; 1] = unsafe { std::mem::zeroed() };
    iov[0].iov_base = fragment.as_ptr() as *mut libc::c_void;
    iov[0].iov_len = fragment.len();

    let mut _control_storage = Vec::<usize>::new();
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as _) } as usize;
        let usize_len = space.div_ceil(std::mem::size_of::<usize>());
        _control_storage = vec![0usize; usize_len];
        msg.msg_control = _control_storage.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = space as _;
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = unsafe { libc::CMSG_LEN(std::mem::size_of_val(fds) as _) } as _;
        let data = unsafe { libc::CMSG_DATA(cmsg) } as *mut RawFd;
        for (index, value) in fds.iter().enumerate() {
            unsafe { data.add(index).write(*value) };
        }
    }

    loop {
        let n = unsafe { libc::sendmsg(fd, &msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            panic!("sendmsg failed: {err}");
        }
        assert_eq!(n as usize, fragment.len());
        break;
    }
}

#[test]
fn fragmented_header_read_reassembles_successfully() {
    let (sender, receiver) = socketpair();
    let frame = sample_frame(dev_null_fds(2));
    let fd_values: Vec<RawFd> = frame.fds.iter().map(AsRawFd::as_raw_fd).collect();
    let payload = serde_json::to_vec(&frame.payload).expect("payload");
    let header = encode_header(
        frame.kind,
        &frame.transfer_id,
        frame.frame_sequence,
        frame.fds.len() as u16,
        frame.flags,
        payload.len() as u32,
    )
    .expect("header");

    let (first_fragment_tx, first_fragment_rx) = std::sync::mpsc::sync_channel::<usize>(1);
    set_first_fragment_tx(Some(first_fragment_tx));

    let payload_len = payload.len();
    let sender_thread = std::thread::spawn(move || {
        // Send first fragment (30 bytes) with SCM fds
        unsafe {
            send_fragment_with_fds(sender.as_raw_fd(), &header[..30], &fd_values);
        }

        // Await exact receiver first-fragment consumption event before sending remainder
        let received_first = first_fragment_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("receiver must signal receipt of first fragment before remainder is sent");
        assert_eq!(received_first, 30);

        // Now send second fragment (remaining 30 bytes of header)
        let written2 = unsafe {
            libc::write(
                sender.as_raw_fd(),
                header[30..].as_ptr() as *const libc::c_void,
                30,
            )
        };
        assert_eq!(written2, 30);

        // Send payload
        let written_payload = unsafe {
            libc::write(
                sender.as_raw_fd(),
                payload.as_ptr() as *const libc::c_void,
                payload_len,
            )
        };
        assert_eq!(written_payload, payload_len as isize);
    });

    let got =
        recv_frame(receiver.as_raw_fd()).expect("recv_frame must reassemble fragmented header");
    set_first_fragment_tx(None);
    sender_thread.join().expect("sender thread join");

    assert_eq!(got.kind, frame.kind);
    assert_eq!(got.transfer_id, frame.transfer_id);
    assert_eq!(got.frame_sequence, frame.frame_sequence);
    assert_eq!(got.payload, frame.payload);
    assert_eq!(got.fds.len(), 2);
    for fd in &got.fds {
        assert!(is_cloexec(fd.as_raw_fd()), "FD_CLOEXEC must be set");
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let res = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) };
        assert_eq!(res, 0, "received SCM fd must be a valid open descriptor");
    }
}
