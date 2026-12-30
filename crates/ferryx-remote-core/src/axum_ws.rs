//! Bridges `axum::extract::ws::WebSocket` into a Tokio `AsyncRead + AsyncWrite` byte stream
//! for the Noise IK attach handshake, relay mux, and forwarded byte tunnels.

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_util::{Sink as _, Stream as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The largest WebSocket message one `poll_write` sends, the relay mux segment size.
const MAX_WRITE_MESSAGE: usize = 32 * 1024;

/// Zero-copy remainder buffer for WebSocket frames.
///
/// Using `bytes::Bytes::split_to` advances an internal pointer in O(1) without allocating or
/// shifting unread bytes, avoiding the O(N^2) `Vec::drain(..take).collect()` behavior under
/// small header/payload reads (Noise IK, SSHv2).
#[derive(Default)]
struct WsReadBuffer {
    pending: Bytes,
}

impl WsReadBuffer {
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    fn drain_into(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let take = buf.remaining().min(self.pending.len());
        if take > 0 {
            let chunk = self.pending.split_to(take);
            buf.put_slice(&chunk);
        }
        true
    }

    fn push_and_drain(&mut self, mut data: Bytes, buf: &mut ReadBuf<'_>) -> bool {
        if data.is_empty() {
            return false;
        }
        debug_assert!(self.pending.is_empty());
        let take = buf.remaining().min(data.len());
        if take > 0 {
            let head = data.split_to(take);
            buf.put_slice(&head);
        }
        self.pending = data;
        true
    }
}

pub struct AxumWebSocketStream {
    socket: axum::extract::ws::WebSocket,
    read_buffer: WsReadBuffer,
    eof: bool,
}

impl AxumWebSocketStream {
    pub fn new(socket: axum::extract::ws::WebSocket) -> Self {
        Self {
            socket,
            read_buffer: WsReadBuffer::default(),
            eof: false,
        }
    }
}

impl AsyncRead for AxumWebSocketStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if self.read_buffer.drain_into(buf) {
                return Poll::Ready(Ok(()));
            }
            if self.eof {
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut self.socket).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    self.eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(std::io::Error::other(error)))
                }
                Poll::Ready(Some(Ok(message))) => match message {
                    axum::extract::ws::Message::Binary(data) => {
                        if self.read_buffer.push_and_drain(data, buf) {
                            return Poll::Ready(Ok(()));
                        }
                    }
                    axum::extract::ws::Message::Text(text) => {
                        if self
                            .read_buffer
                            .push_and_drain(Bytes::copy_from_slice(text.as_bytes()), buf)
                        {
                            return Poll::Ready(Ok(()));
                        }
                    }
                    axum::extract::ws::Message::Close(_) => {
                        self.eof = true;
                        return Poll::Ready(Ok(()));
                    }
                    _ => {}
                },
            }
        }
    }
}

impl AsyncWrite for AxumWebSocketStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match Pin::new(&mut self.socket).poll_ready(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Err(std::io::Error::other(error))),
            Poll::Ready(Ok(())) => {
                // One message per write must fit an end-to-end attach frame (MAX_ATTACH_FRAME);
                // a writer that flushes a large buffer at once (russh) gets a partial write.
                let data = &data[..data.len().min(MAX_WRITE_MESSAGE)];
                match Pin::new(&mut self.socket)
                    .start_send(axum::extract::ws::Message::Binary(data.to_vec().into()))
                {
                    Ok(()) => Poll::Ready(Ok(data.len())),
                    Err(error) => Poll::Ready(Err(std::io::Error::other(error))),
                }
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.socket)
            .poll_flush(cx)
            .map_err(std::io::Error::other)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let _ = Pin::new(&mut self.socket).start_send(axum::extract::ws::Message::Close(None));
        Pin::new(&mut self.socket)
            .poll_flush(cx)
            .map_err(std::io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn ws_read_buffer_handles_one_byte_partial_and_empty_frames() {
        let mut rb = WsReadBuffer::default();
        assert!(rb.is_empty());

        // Empty frame is ignored so AsyncRead never mistakes it for EOF.
        let mut scratch = [0u8; 8];
        let mut empty_dst = ReadBuf::new(&mut scratch);
        assert!(!rb.push_and_drain(Bytes::new(), &mut empty_dst));
        assert_eq!(empty_dst.filled().len(), 0);
        assert!(rb.is_empty());

        // Push a 10-byte frame while reading 1 byte at a time (Noise IK / SSH header pattern).
        let payload = Bytes::from_static(b"0123456789");
        let mut out = Vec::new();
        let mut one = [0u8; 1];
        {
            let mut dst = ReadBuf::new(&mut one);
            assert!(rb.push_and_drain(payload, &mut dst));
            out.extend_from_slice(dst.filled());
        }
        assert!(!rb.is_empty());
        while !rb.is_empty() {
            let mut dst = ReadBuf::new(&mut one);
            assert!(rb.drain_into(&mut dst));
            out.extend_from_slice(dst.filled());
        }
        assert_eq!(out, b"0123456789");
        assert!(rb.is_empty());

        // Chunked partial reads across a 64 KiB frame preserve exact byte order.
        let big: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 251) as u8).collect();
        let mut recovered = Vec::with_capacity(big.len());
        let mut step_sizes = [1usize, 3, 17, 1024, 4096].into_iter().cycle();
        let mut first = vec![0u8; step_sizes.next().unwrap()];
        {
            let mut dst = ReadBuf::new(&mut first);
            assert!(rb.push_and_drain(Bytes::from(big.clone()), &mut dst));
            recovered.extend_from_slice(dst.filled());
        }
        while !rb.is_empty() {
            let mut chunk = vec![0u8; step_sizes.next().unwrap()];
            let mut dst = ReadBuf::new(&mut chunk);
            assert!(rb.drain_into(&mut dst));
            recovered.extend_from_slice(dst.filled());
        }
        assert_eq!(recovered, big);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_axum_ws_read_buffer_small_header_reads() {
        const FRAME_LEN: usize = 64 * 1024;
        const FRAMES: usize = 400; // 25 MiB total
        let frame = Bytes::from(vec![0x5Au8; FRAME_LEN]);
        let mut rb = WsReadBuffer::default();
        let mut hdr1 = [0u8; 1];
        let mut hdr3 = [0u8; 3];
        let mut body = [0u8; 1024];

        let start = Instant::now();
        let mut total_bytes = 0usize;
        for _ in 0..FRAMES {
            let mut dst = ReadBuf::new(&mut hdr1);
            rb.push_and_drain(frame.clone(), &mut dst);
            total_bytes += dst.filled().len();
            let mut step = 1usize;
            while !rb.is_empty() {
                match step % 3 {
                    0 => {
                        let mut d = ReadBuf::new(&mut hdr1);
                        rb.drain_into(&mut d);
                        total_bytes += d.filled().len();
                    }
                    1 => {
                        let mut d = ReadBuf::new(&mut hdr3);
                        rb.drain_into(&mut d);
                        total_bytes += d.filled().len();
                    }
                    _ => {
                        let mut d = ReadBuf::new(&mut body);
                        rb.drain_into(&mut d);
                        total_bytes += d.filled().len();
                    }
                }
                step += 1;
            }
        }
        let elapsed = start.elapsed();
        assert_eq!(total_bytes, FRAME_LEN * FRAMES);
        let mb_per_s = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64().max(1e-9);
        println!(
            "10WH_BENCH axum_ws_read_1b_3b_1k bytes={} elapsed_ms={:.3} throughput_mb_s={:.1}",
            total_bytes,
            elapsed.as_secs_f64() * 1000.0,
            mb_per_s
        );
    }
}
