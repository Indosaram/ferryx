use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{Sink, Stream};
use snow::{params::NoiseParams, Builder};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tokio_tungstenite::WebSocketStream;

use crate::identity::AttachIdentity;

pub const MAX_ATTACH_FRAME: usize = 65519;
/// Most plaintext one frame carries: its ciphertext is the 16-byte tag longer and has to stay within
/// [`MAX_ATTACH_FRAME`].
pub const MAX_ATTACH_PLAINTEXT: usize = MAX_ATTACH_FRAME - 16;
pub const MAX_HANDSHAKE_MESSAGE: usize = 65_535;
pub const ATTACH_PROLOGUE_PREFIX: &str = "ferryx-attach-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachError {
    BadKeyEncoding,
    KeyNotBound,
    HandshakeFailed(String),
    FrameTooLarge(usize),
    StreamClosed,
    DecryptFailed(String),
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadKeyEncoding => write!(formatter, "ATTACH_KEY_INVALID"),
            Self::KeyNotBound => write!(formatter, "ATTACH_KEY_NOT_BOUND"),
            Self::HandshakeFailed(message) => {
                write!(formatter, "ATTACH_HANDSHAKE_FAILED: {message}")
            }
            Self::FrameTooLarge(size) => write!(formatter, "ATTACH_FRAME_TOO_LARGE: {size}"),
            Self::StreamClosed => write!(formatter, "ATTACH_STREAM_CLOSED"),
            Self::DecryptFailed(message) => write!(formatter, "ATTACH_DECRYPT_FAILED: {message}"),
        }
    }
}

impl std::error::Error for AttachError {}

fn attach_prologue(machine_id: &str, session_id: &str, enrollment_epoch: &str) -> Vec<u8> {
    format!("{ATTACH_PROLOGUE_PREFIX}:{machine_id}:{session_id}:{enrollment_epoch}").into_bytes()
}

/// The one Noise pattern every attach peer speaks.
pub fn noise_params() -> Result<NoiseParams, AttachError> {
    "Noise_IK_25519_ChaChaPoly_BLAKE2s"
        .parse()
        .map_err(|error: snow::Error| AttachError::HandshakeFailed(error.to_string()))
}

/// Decodes a standard-base64 X25519 key, refusing anything that is not exactly 32 bytes.
pub fn decode_key(value: &str) -> Result<[u8; 32], AttachError> {
    let bytes = STANDARD
        .decode(value)
        .map_err(|_| AttachError::BadKeyEncoding)?;
    bytes.try_into().map_err(|_| AttachError::BadKeyEncoding)
}

pub struct AttachResponder {
    static_private: [u8; 32],
    prologue: Vec<u8>,
}

impl AttachResponder {
    pub fn new(
        identity: &AttachIdentity,
        machine_id: &str,
        session_id: &str,
        enrollment_epoch: &str,
    ) -> Result<Self, AttachError> {
        Ok(Self {
            static_private: decode_key(&identity.private_key)?,
            prologue: attach_prologue(machine_id, session_id, enrollment_epoch),
        })
    }

    /// Completes the handshake as the machine side. `authorize` receives the
    /// device's static attach key and must bind it to a live, unrevoked device
    /// for this machine before any framed byte is accepted.
    pub async fn accept<S>(
        &self,
        stream: S,
        authorize: impl Fn(&[u8; 32]) -> bool,
    ) -> Result<(SecureStream<S>, [u8; 32]), AttachError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut stream = stream;
        let mut handshake = Builder::new(noise_params()?)
            .local_private_key(&self.static_private)
            .prologue(&self.prologue)
            .build_responder()
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;

        let first = read_frame(&mut stream, MAX_HANDSHAKE_MESSAGE).await?;
        let mut payload = vec![0u8; 65535];
        handshake
            .read_message(&first, &mut payload)
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
        let initiator_static = handshake
            .get_remote_static()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or(AttachError::BadKeyEncoding)?;
        let authorized = authorize(&initiator_static);
        // Carry refusal inside the authenticated Noise response, never as relay-controlled
        // plaintext. Legacy initiators ignore the handshake payload and observe EOF; they
        // still never reach the gateway. An accepted response retains the old empty payload.
        let response_payload: &[u8] = if authorized {
            &[]
        } else {
            b"ATTACH_KEY_NOT_BOUND"
        };
        let mut second = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        let written = handshake
            .write_message(response_payload, &mut second)
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
        write_frame(&mut stream, &second[..written]).await?;
        if !authorized {
            return Err(AttachError::KeyNotBound);
        }

        let transport = handshake
            .into_transport_mode()
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
        Ok((SecureStream::new(stream, transport), initiator_static))
    }
}

pub struct AttachInitiator {
    static_private: [u8; 32],
    responder_static: [u8; 32],
    prologue: Vec<u8>,
}

impl AttachInitiator {
    pub fn new(
        device_private_key: &[u8; 32],
        machine_attach_public_key: &str,
        machine_id: &str,
        session_id: &str,
        enrollment_epoch: &str,
    ) -> Result<Self, AttachError> {
        Ok(Self {
            static_private: *device_private_key,
            responder_static: decode_key(machine_attach_public_key)?,
            prologue: attach_prologue(machine_id, session_id, enrollment_epoch),
        })
    }

    pub async fn connect<S>(&self, stream: S) -> Result<(SecureStream<S>, [u8; 32]), AttachError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut stream = stream;
        let mut handshake = Builder::new(noise_params()?)
            .local_private_key(&self.static_private)
            .remote_public_key(&self.responder_static)
            .prologue(&self.prologue)
            .build_initiator()
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;

        let mut first = vec![0u8; MAX_HANDSHAKE_MESSAGE];
        let written = handshake
            .write_message(&[], &mut first)
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
        write_frame(&mut stream, &first[..written]).await?;

        let second = read_frame(&mut stream, MAX_HANDSHAKE_MESSAGE).await?;
        let mut payload = vec![0u8; 65535];
        let payload_len = handshake
            .read_message(&second, &mut payload)
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
        if &payload[..payload_len] == b"ATTACH_KEY_NOT_BOUND" {
            return Err(AttachError::KeyNotBound);
        }
        let responder_static = handshake
            .get_remote_static()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or(AttachError::BadKeyEncoding)?;

        let transport = handshake
            .into_transport_mode()
            .map_err(|error| AttachError::HandshakeFailed(error.to_string()))?;
        Ok((SecureStream::new(stream, transport), responder_static))
    }
}

/// Both halves are public so a multiplexer can split the byte stream and share the transport
/// state between a reader and a writer task.
pub struct SecureStream<S> {
    pub inner: S,
    pub transport: snow::TransportState,
}

impl<S> SecureStream<S> {
    fn new(inner: S, transport: snow::TransportState) -> Self {
        Self { inner, transport }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> SecureStream<S> {
    pub async fn send_frame(&mut self, plaintext: &[u8]) -> Result<(), AttachError> {
        if plaintext.len() > MAX_ATTACH_PLAINTEXT {
            return Err(AttachError::FrameTooLarge(plaintext.len()));
        }
        let mut framed = vec![0u8; 4 + plaintext.len() + 16];
        let written = self
            .transport
            .write_message(plaintext, &mut framed[4..])
            .map_err(|error| AttachError::DecryptFailed(error.to_string()))?;
        if written > MAX_ATTACH_FRAME {
            return Err(AttachError::FrameTooLarge(written));
        }
        framed[..4].copy_from_slice(&(written as u32).to_be_bytes());
        self.inner
            .write_all(&framed[..4 + written])
            .await
            .map_err(|_| AttachError::StreamClosed)?;
        self.inner
            .flush()
            .await
            .map_err(|_| AttachError::StreamClosed)?;
        Ok(())
    }

    pub async fn recv_frame(&mut self) -> Result<Vec<u8>, AttachError> {
        let frame = read_frame(&mut self.inner, MAX_ATTACH_FRAME + 16).await?;
        let mut plaintext = vec![0u8; frame.len().max(1)];
        let read = self
            .transport
            .read_message(&frame, &mut plaintext)
            .map_err(|error| AttachError::DecryptFailed(error.to_string()))?;
        plaintext.truncate(read);
        Ok(plaintext)
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

pub struct WebSocketByteStream<S> {
    inner: WebSocketStream<S>,
    pending: Vec<u8>,
    offset: usize,
    cut: Arc<AtomicBool>,
}

impl<S> WebSocketByteStream<S> {
    pub fn new(inner: WebSocketStream<S>) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            offset: 0,
            cut: Arc::default(),
        }
    }

    /// Set once the peer closed with a code other than normal, before the read that ends the
    /// stream returns. Reading ends the same way either way; a caller that must tell a finished
    /// stream from a cut one asks this.
    pub fn cut_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cut)
    }

    pub fn into_inner(self) -> WebSocketStream<S> {
        self.inner
    }
}

impl<S> AsyncRead for WebSocketByteStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.offset < this.pending.len() {
                let remaining = &this.pending[this.offset..];
                let take = remaining.len().min(buffer.remaining());
                buffer.put_slice(&remaining[..take]);
                this.offset += take;
                if this.offset == this.pending.len() {
                    this.pending.clear();
                    this.offset = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(Message::Binary(bytes)))) => {
                    this.pending = bytes.to_vec();
                    this.offset = 0;
                }
                Poll::Ready(Some(Ok(Message::Text(text)))) => {
                    this.pending = text.as_str().as_bytes().to_vec();
                    this.offset = 0;
                }
                Poll::Ready(Some(Ok(Message::Ping(_))))
                | Poll::Ready(Some(Ok(Message::Pong(_))))
                | Poll::Ready(Some(Ok(Message::Frame(_)))) => continue,
                Poll::Ready(Some(Ok(Message::Close(frame)))) => {
                    if frame.is_some_and(|frame| frame.code != CloseCode::Normal) {
                        this.cut.store(true, Ordering::SeqCst);
                    }
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(std::io::Error::other(error.to_string())));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S> AsyncWrite for WebSocketByteStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(error)) => {
                return Poll::Ready(Err(std::io::Error::other(error.to_string())));
            }
            Poll::Pending => return Poll::Pending,
        }
        match Pin::new(&mut this.inner).start_send(Message::Binary(Bytes::from(buffer.to_vec()))) {
            Ok(()) => Poll::Ready(Ok(buffer.len())),
            Err(error) => Poll::Ready(Err(std::io::Error::other(error.to_string()))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(error)) => Poll::Ready(Err(std::io::Error::other(error.to_string()))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_close(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(error)) => Poll::Ready(Err(std::io::Error::other(error.to_string()))),
            Poll::Pending => Poll::Pending,
        }
    }
}

pub async fn write_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    bytes: &[u8],
) -> Result<(), AttachError> {
    let mut framed = Vec::with_capacity(4 + bytes.len());
    write_frame_buffered(stream, bytes, &mut framed).await?;
    stream
        .flush()
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    Ok(())
}

/// Writes one length-prefixed frame using a caller-owned scratch buffer without flushing,
/// allowing multiplexed writers to coalesce flushes across back-to-back queued frames.
pub async fn write_frame_buffered<S: AsyncWrite + Unpin>(
    stream: &mut S,
    bytes: &[u8],
    scratch: &mut Vec<u8>,
) -> Result<(), AttachError> {
    if bytes.len() > MAX_ATTACH_FRAME {
        return Err(AttachError::FrameTooLarge(bytes.len()));
    }
    // One buffer -> one WebSocket message on the byte-stream adapters; 4 + MAX_ATTACH_FRAME
    // stays under the relay's 64 KiB per-message cap. Readers reassemble the byte stream.
    scratch.clear();
    scratch.reserve(4 + bytes.len());
    scratch.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    scratch.extend_from_slice(bytes);
    stream
        .write_all(scratch)
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    Ok(())
}

pub async fn read_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    max: usize,
) -> Result<Vec<u8>, AttachError> {
    read_frame_or_end(stream, max)
        .await?
        .ok_or(AttachError::StreamClosed)
}

/// Like [`read_frame`], but a stream that ends exactly at a frame boundary is the peer
/// finishing the session, not a failure: it answers `None`. An end inside a frame is still
/// `StreamClosed`.
pub async fn read_frame_or_end<S: AsyncRead + Unpin>(
    stream: &mut S,
    max: usize,
) -> Result<Option<Vec<u8>>, AttachError> {
    let mut header = [0u8; 4];
    let first = stream
        .read(&mut header[..1])
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    if first == 0 {
        return Ok(None);
    }
    stream
        .read_exact(&mut header[1..])
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    let length = u32::from_be_bytes(header) as usize;
    if length > max {
        return Err(AttachError::FrameTooLarge(length));
    }
    let mut buffer = vec![0u8; length];
    stream
        .read_exact(&mut buffer)
        .await
        .map_err(|_| AttachError::StreamClosed)?;
    Ok(Some(buffer))
}
