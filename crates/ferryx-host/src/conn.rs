use std::sync::Arc;

use fxsh::frame::{Frame, FLAG_ERROR, FLAG_RESPONSE, MAJOR, MINOR};
use fxsh::messages::*;
use fxsh::types::*;
use fxsh::{
    decode_frame, Decoded, ErrorDetail, FatalFrameError, Message, Reason, Uuid, CAP_V1_REQUIRED,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::host::HostShared;
use crate::outbox::{run_writer, ConnHandle, Outbox};

pub struct HostInfo {
    pub supervisor: Supervisor,
    pub pid: u32,
    pub process_start_time: u64,
    pub version: String,
}

fn send_error(outbox: &Outbox, session: Uuid, rid: u64, flags: u16, d: ErrorDetail, text: &str) {
    outbox.push_frame(
        Frame {
            session_id: session,
            request_id: rid,
            flags: flags | FLAG_ERROR,
            message: Message::Error(d.to_frame(text)),
        }
        .encode(),
    );
}

pub async fn serve_connection<R, W>(
    host: Arc<HostShared>,
    info: Arc<HostInfo>,
    mut reader: R,
    writer: W,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let outbox = Arc::new(Outbox::default());
    let conn = ConnHandle {
        id: host.next_conn_id(),
        outbox: outbox.clone(),
    };
    let writer_task = tokio::spawn(run_writer(outbox.clone(), writer));
    host.register_conn(conn.clone());

    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut offset: usize = 0;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut hello_done = false;
    'conn: loop {
        loop {
            match decode_frame(&buf[offset..]) {
                Ok(Decoded::NeedMore) => break,
                Ok(Decoded::Rejected {
                    consumed,
                    header,
                    error,
                }) => {
                    offset += consumed;
                    let detail = match error {
                        PayloadError::UnknownCommand(command) => {
                            ErrorDetail::UnknownCommand { command }
                        }
                        PayloadError::Violation(reason) => ErrorDetail::ProtocolViolation(reason),
                    };
                    let fatal = matches!(error, PayloadError::Violation(_));
                    send_error(
                        &outbox,
                        header.session_id,
                        header.request_id,
                        FLAG_RESPONSE,
                        detail,
                        "rejected frame",
                    );
                    if fatal {
                        break 'conn;
                    }
                }
                Ok(Decoded::Frame {
                    consumed,
                    header,
                    frame,
                }) => {
                    offset += consumed;
                    if !hello_done {
                        match frame.message {
                            Message::Hello(h) => {
                                if h.major != MAJOR {
                                    send_error(
                                        &outbox,
                                        Uuid::default(),
                                        header.request_id,
                                        FLAG_RESPONSE,
                                        ErrorDetail::VersionUnsupported {
                                            host_major: MAJOR,
                                            host_minor: MINOR,
                                        },
                                        "unsupported major version",
                                    );
                                    break 'conn;
                                }
                                if let Some(bit) = (0..5u8).find(|b| {
                                    CAP_V1_REQUIRED & (1 << b) != 0
                                        && h.capabilities & (1 << b) == 0
                                }) {
                                    send_error(
                                        &outbox,
                                        Uuid::default(),
                                        header.request_id,
                                        FLAG_RESPONSE,
                                        ErrorDetail::UnsupportedCapability {
                                            capability_bit: bit,
                                        },
                                        "client lacks a required capability",
                                    );
                                    break 'conn;
                                }
                                outbox.push_frame(
                                    Frame {
                                        session_id: Uuid::default(),
                                        request_id: header.request_id,
                                        flags: FLAG_RESPONSE,
                                        message: Message::HelloAck(HelloAck {
                                            major: MAJOR,
                                            minor: MINOR,
                                            capabilities: CAP_V1_REQUIRED,
                                            host_instance_id: host.instance_id,
                                            supervisor: info.supervisor,
                                            pid: info.pid,
                                            process_start_time: info.process_start_time,
                                            host_version: info.version.clone(),
                                        }),
                                    }
                                    .encode(),
                                );
                                hello_done = true;
                            }
                            _ => {
                                send_error(
                                    &outbox,
                                    header.session_id,
                                    header.request_id,
                                    FLAG_RESPONSE,
                                    ErrorDetail::ProtocolViolation(Reason::BadOrder),
                                    "Hello must be the first frame",
                                );
                                break 'conn;
                            }
                        }
                        continue;
                    }
                    if matches!(frame.message, Message::Hello(_)) {
                        send_error(
                            &outbox,
                            header.session_id,
                            header.request_id,
                            FLAG_RESPONSE,
                            ErrorDetail::ProtocolViolation(Reason::BadOrder),
                            "duplicate Hello",
                        );
                        break 'conn;
                    }
                    host.handle(&conn, frame);
                }
                Err(FatalFrameError::PayloadTooLarge(_))
                | Err(FatalFrameError::BadMagic)
                | Err(FatalFrameError::UndefinedFlags(_))
                | Err(FatalFrameError::Truncated) => break 'conn,
            }
        }
        if offset > 0 {
            if offset == buf.len() {
                buf.clear();
            } else {
                buf.drain(..offset);
            }
            offset = 0;
        }
        if outbox.is_closed() {
            break;
        }
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    host.conn_closed(conn.id);
    outbox.close();
    let _ = writer_task.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_decode_handles_partial_and_multi_frame_chunks_without_loss() {
        let mut wire = Vec::new();
        let count = 256u64;
        for req_id in 0..count {
            wire.extend_from_slice(
                &Frame {
                    session_id: Uuid::default(),
                    request_id: req_id,
                    flags: 0,
                    message: Message::GetSessionState,
                }
                .encode(),
            );
        }
        // Feed in awkward 37-byte chunks to exercise partial-frame compaction.
        let mut buf = Vec::new();
        let mut offset = 0usize;
        let mut decoded_ids = Vec::new();
        for piece in wire.chunks(37) {
            buf.extend_from_slice(piece);
            loop {
                match decode_frame(&buf[offset..]) {
                    Ok(Decoded::NeedMore) => break,
                    Ok(Decoded::Frame {
                        consumed, frame, ..
                    }) => {
                        offset += consumed;
                        assert!(matches!(frame.message, Message::GetSessionState));
                        decoded_ids.push(frame.request_id);
                    }
                    other => panic!("unexpected decode result: {other:?}"),
                }
            }
            if offset > 0 {
                if offset == buf.len() {
                    buf.clear();
                } else {
                    buf.drain(..offset);
                }
                offset = 0;
            }
        }
        assert!(buf.is_empty());
        assert_eq!(decoded_ids, (0..count).collect::<Vec<_>>());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_cursor_frame_decode_50k_frames() {
        let mut wire = Vec::with_capacity(50_000 * 48);
        for req_id in 0..50_000u64 {
            wire.extend_from_slice(
                &Frame {
                    session_id: Uuid::default(),
                    request_id: req_id,
                    flags: 0,
                    message: Message::GetSessionState,
                }
                .encode(),
            );
        }
        let started = std::time::Instant::now();
        let mut buf = Vec::with_capacity(64 * 1024);
        let mut offset = 0usize;
        let mut count = 0usize;
        for chunk in wire.chunks(64 * 1024) {
            buf.extend_from_slice(chunk);
            loop {
                match decode_frame(&buf[offset..]) {
                    Ok(Decoded::NeedMore) => break,
                    Ok(Decoded::Frame { consumed, .. }) => {
                        offset += consumed;
                        count += 1;
                    }
                    other => panic!("unexpected decode: {other:?}"),
                }
            }
            if offset > 0 {
                if offset == buf.len() {
                    buf.clear();
                } else {
                    buf.drain(..offset);
                }
                offset = 0;
            }
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(count, 50_000);
        println!(
            "10WH_BENCH ferryx_host::conn_cursor_decode frames={count} bytes={} elapsed_ms={elapsed_ms:.3}",
            wire.len()
        );
    }
}
