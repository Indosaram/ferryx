//! Bridges `axum::extract::ws::WebSocket` into a Tokio `AsyncRead + AsyncWrite` byte stream
//! for the Noise IK attach handshake, relay mux, and forwarded byte tunnels.

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{Sink as _, Stream as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The largest WebSocket message one `poll_write` sends, the relay mux segment size.
const MAX_WRITE_MESSAGE: usize = 32 * 1024;

pub struct AxumWebSocketStream {
    socket: axum::extract::ws::WebSocket,
    read_buffer: Vec<u8>,
    eof: bool,
}

impl AxumWebSocketStream {
    pub fn new(socket: axum::extract::ws::WebSocket) -> Self {
        Self {
            socket,
            read_buffer: Vec::new(),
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
        loop {
            if !self.read_buffer.is_empty() {
                let take = buf.remaining().min(self.read_buffer.len());
                let data: Vec<u8> = self.read_buffer.drain(..take).collect();
                buf.put_slice(&data);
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
                        self.read_buffer.extend_from_slice(&data);
                    }
                    axum::extract::ws::Message::Text(text) => {
                        self.read_buffer.extend_from_slice(text.as_bytes());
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
