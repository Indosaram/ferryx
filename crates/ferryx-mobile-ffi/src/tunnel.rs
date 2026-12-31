//! The decrypted byte stream to one machine, for the account tunnel of the JavaScript app.
//!
//! Rust runs the Noise IK handshake over every route and hands out plaintext only after the
//! machine proved its pinned key. Over a relay or a direct route it also dials the socket. A
//! WebRTC data channel belongs to JavaScript, which lends its ciphertext as a [`ByteCarrier`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_attach_core::{AttachIdentity, AttachInitiator, SecureStream};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;

use crate::attach_bridge::{
    self, BridgeError, SecureReader, SecureWriter, StreamParams, TunnelStream,
};
use crate::runtime;

/// Bytes buffered per direction between a carrier and the handshake.
const CARRIER_BUFFER: usize = 256 * 1024;
/// How long a closing tunnel waits for the socket to take its close frame.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// The transport a JavaScript carrier failed on. The tunnel ends as `BridgeError.Unreachable`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CarrierError {
    #[error("{message}")]
    Failed { message: String },
}

impl From<uniffi::UnexpectedUniFFICallbackError> for CarrierError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed {
            message: error.to_string(),
        }
    }
}

/// An open, ordered, reliable byte transport JavaScript owns. It carries ciphertext only, and may
/// cut or join the bytes anywhere.
#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait ByteCarrier: Send + Sync {
    /// The next bytes, or `None` once the transport has closed. Never called concurrently.
    async fn receive(&self) -> Result<Option<Vec<u8>>, CarrierError>;
    /// Resolves when the transport can take more.
    async fn send(&self, bytes: Vec<u8>) -> Result<(), CarrierError>;
    /// Called once, when the tunnel is done or could not open. Nothing is called after it.
    fn close(&self);
}

trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}
type BoxedTransport = Box<dyn Transport>;

/// The plaintext byte stream of one tunnel. Reads and writes may overlap each other.
#[derive(uniffi::Object)]
pub struct Tunnel {
    reader: Mutex<Option<SecureReader<ReadHalf<BoxedTransport>>>>,
    writer: Mutex<Option<SecureWriter<WriteHalf<BoxedTransport>>>>,
    carrier: Mutex<Option<CarrierLink>>,
    closed: watch::Sender<bool>,
}

impl Tunnel {
    fn over<S>(secure: SecureStream<S>, carrier: Option<CarrierLink>) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (reader, writer) = attach_bridge::split_secure(SecureStream {
            inner: Box::new(secure.inner) as BoxedTransport,
            transport: secure.transport,
        });
        Arc::new(Self {
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
            carrier: Mutex::new(carrier),
            closed: watch::Sender::new(false),
        })
    }

    /// Dials the relay or direct route of `params` as its pin allows. The keys and pins are in
    /// `dir`.
    pub async fn open(
        dir: &Path,
        params: &StreamParams,
        timeout: Duration,
    ) -> Result<Arc<Self>, BridgeError> {
        attach_bridge::tunnel_target(params)?;
        let identity = attach_bridge::device_identity(dir).await?;
        let secure: TunnelStream =
            attach_bridge::open_pinned_stream(dir, &identity, params, timeout).await?;
        Ok(Self::over(secure, None))
    }

    /// Completes the handshake of `params` over `carrier`, as its pin allows. `params` binds the
    /// session id of the relay session that arranged the carrier.
    pub async fn open_over(
        dir: &Path,
        params: &StreamParams,
        carrier: Arc<dyn ByteCarrier>,
        timeout: Duration,
    ) -> Result<Arc<Self>, BridgeError> {
        // Dropping the link on any refusal below closes the carrier.
        let (link, stream) = CarrierLink::over(carrier);
        attach_bridge::validate_session(params)?;
        attach_bridge::pin_store(dir, params, attach_bridge::check_pin).await?;
        let identity = attach_bridge::device_identity(dir).await?;
        let secure = tokio::time::timeout(timeout, handshake(stream, &identity, params))
            .await
            .map_err(|_| BridgeError::Timeout)??;
        attach_bridge::pin_store(dir, params, attach_bridge::record_pin).await?;
        Ok(Self::over(secure, Some(link)))
    }

    /// Runs `work` until it ends or the tunnel is closed.
    async fn unless_closed<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, BridgeError>>,
    ) -> Result<T, BridgeError> {
        let mut closed = self.closed.subscribe();
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => Err(BridgeError::Unreachable),
            result = work => result,
        }
    }

    /// The next plaintext, or `None` once the machine has finished the stream.
    pub async fn read_next(&self) -> Result<Option<Vec<u8>>, BridgeError> {
        self.unless_closed(async {
            let mut reader = self.reader.lock().await;
            reader
                .as_mut()
                .ok_or(BridgeError::Unreachable)?
                .read()
                .await
        })
        .await
    }

    /// Sends `bytes` in order; returns when the socket has taken them.
    pub async fn write_all(&self, bytes: &[u8]) -> Result<(), BridgeError> {
        self.unless_closed(async {
            let mut writer = self.writer.lock().await;
            writer
                .as_mut()
                .ok_or(BridgeError::Unreachable)?
                .write(bytes)
                .await
        })
        .await
    }

    /// Ends the stream and drops the socket. Pending reads and writes fail.
    pub async fn shut_down(&self) {
        self.closed.send_replace(true);
        if let Some(mut writer) = self.writer.lock().await.take() {
            let _ = tokio::time::timeout(CLOSE_WAIT, writer.shutdown()).await;
        }
        if let Some(mut link) = self.carrier.lock().await.take() {
            let _ = tokio::time::timeout(CLOSE_WAIT, &mut link.sending).await;
        }
        self.reader.lock().await.take();
    }
}

async fn handshake(
    stream: DuplexStream,
    identity: &AttachIdentity,
    params: &StreamParams,
) -> Result<SecureStream<DuplexStream>, BridgeError> {
    let private = STANDARD
        .decode(&identity.private_key)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or(BridgeError::StoreFailed)?;
    let initiator = AttachInitiator::new(
        &private,
        &params.pinned_machine_attach_public_key,
        &params.machine_id,
        &params.session_id,
        &params.enrollment_epoch,
    )
    .map_err(attach_bridge::map_attach_error)?;
    let (secure, _) = initiator
        .connect(stream)
        .await
        .map_err(attach_bridge::map_attach_error)?;
    Ok(secure)
}

/// The two pumps between a carrier and the byte stream a handshake runs on.
struct CarrierLink {
    carrier: Arc<dyn ByteCarrier>,
    receiving: JoinHandle<()>,
    /// Ends once the stream's writing side is shut down and everything written was sent.
    sending: JoinHandle<()>,
}

impl CarrierLink {
    fn over(carrier: Arc<dyn ByteCarrier>) -> (Self, DuplexStream) {
        let (local, remote) = tokio::io::duplex(CARRIER_BUFFER);
        let (mut outgoing, mut incoming) = tokio::io::split(remote);
        let source = Arc::clone(&carrier);
        let receiving = runtime::spawn(async move {
            while let Ok(Some(bytes)) = source.receive().await {
                if incoming.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            let _ = incoming.shutdown().await;
        });
        let sink = Arc::clone(&carrier);
        let sending = runtime::spawn(async move {
            let mut buffer = vec![0u8; 64 * 1024];
            while let Ok(count) = outgoing.read(&mut buffer).await {
                if count == 0 || sink.send(buffer[..count].to_vec()).await.is_err() {
                    break;
                }
            }
        });
        let link = Self {
            carrier,
            receiving,
            sending,
        };
        (link, local)
    }
}

impl Drop for CarrierLink {
    fn drop(&mut self) {
        self.receiving.abort();
        self.sending.abort();
        self.carrier.close();
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ferryx_attach_core::{generate_attach_identity, AttachResponder};
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::{mpsc, oneshot};
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::attach_bridge::{test_machine, DIRECT_ATTACH_SESSION_ID};

    const WAIT: Duration = Duration::from_secs(10);
    /// Message 1 of the IK handshake with an empty payload: an ephemeral key, the sealed static
    /// key and a tag, behind a 4-byte length.
    const HANDSHAKE_MESSAGE: usize = 4 + 32 + 48 + 16;

    async fn echo(mut pipe: DuplexStream) {
        let mut buffer = [0u8; 1024];
        while let Ok(count) = pipe.read(&mut buffer).await {
            if count == 0 || pipe.write_all(&buffer[..count]).await.is_err() {
                break;
            }
        }
    }

    fn direct(addr: SocketAddr, key: String) -> StreamParams {
        StreamParams {
            machine_id: "m1".into(),
            session_id: DIRECT_ATTACH_SESSION_ID.into(),
            enrollment_epoch: "1".into(),
            pinned_machine_attach_public_key: key,
            relay_origin: None,
            direct_ws_url: Some(format!("ws://{addr}")),
        }
    }

    async fn read_exactly(tunnel: &Tunnel, length: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        while bytes.len() < length {
            bytes.extend(tunnel.read_next().await.expect("read").expect("open"));
        }
        bytes
    }

    #[tokio::test]
    async fn a_tunnel_carries_bytes_both_ways_until_it_is_closed() {
        let machine = generate_attach_identity();
        let addr = test_machine::spawn(machine.clone(), "m1", "1", echo).await;
        let dir = tempfile::tempdir().expect("temp");
        let tunnel = Tunnel::open(dir.path(), &direct(addr, machine.public_key), WAIT)
            .await
            .expect("open");
        let payload: Vec<u8> = (0..100_000u32).map(|index| index as u8).collect();
        let (written, echoed) = tokio::join!(
            tunnel.write_all(&payload),
            read_exactly(&tunnel, payload.len())
        );
        assert_eq!(written, Ok(()));
        assert_eq!(echoed, payload);

        // Closing ends a read that is already waiting, and everything after it.
        let (waiting, ()) = tokio::join!(tunnel.read_next(), tunnel.shut_down());
        assert_eq!(waiting, Err(BridgeError::Unreachable));
        assert_eq!(
            tunnel.write_all(b"late").await,
            Err(BridgeError::Unreachable)
        );
    }

    /// A data channel as JavaScript would lend it, cutting every message small.
    struct ChannelCarrier {
        incoming: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
        outgoing: mpsc::UnboundedSender<Vec<u8>>,
        closes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ByteCarrier for ChannelCarrier {
        async fn receive(&self) -> Result<Option<Vec<u8>>, CarrierError> {
            Ok(self.incoming.lock().await.recv().await)
        }

        async fn send(&self, bytes: Vec<u8>) -> Result<(), CarrierError> {
            for chunk in bytes.chunks(1_000) {
                self.outgoing
                    .send(chunk.to_vec())
                    .map_err(|_| CarrierError::Failed {
                        message: "channel closed".into(),
                    })?;
            }
            Ok(())
        }

        fn close(&self) {
            self.closes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The machine's end of a data channel: the real responder over the same two queues.
    fn carrier_to(
        machine: &AttachIdentity,
        session_id: &str,
    ) -> (Arc<ChannelCarrier>, tokio::task::JoinHandle<()>) {
        let (to_phone, incoming) = mpsc::unbounded_channel();
        let (outgoing, mut from_phone) = mpsc::unbounded_channel::<Vec<u8>>();
        let responder = AttachResponder::new(machine, "m1", session_id, "1").expect("responder");
        let (near, far) = tokio::io::duplex(1024 * 1024);
        let (mut far_read, mut far_write) = tokio::io::split(far);
        tokio::spawn(async move {
            while let Some(bytes) = from_phone.recv().await {
                if far_write.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            let _ = far_write.shutdown().await;
        });
        tokio::spawn(async move {
            let mut buffer = [0u8; 700];
            while let Ok(count) = far_read.read(&mut buffer).await {
                if count == 0 || to_phone.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        let serving = tokio::spawn(async move {
            if let Ok((secure, _)) = responder.accept(near, |_| true).await {
                echo(attach_bridge::secure_byte_stream(secure)).await;
            }
        });
        let carrier = Arc::new(ChannelCarrier {
            incoming: Mutex::new(incoming),
            outgoing,
            closes: AtomicUsize::new(0),
        });
        (carrier, serving)
    }

    fn channel_params(key: String) -> StreamParams {
        StreamParams {
            machine_id: "m1".into(),
            session_id: "rtc-session".into(),
            enrollment_epoch: "1".into(),
            pinned_machine_attach_public_key: key,
            relay_origin: None,
            direct_ws_url: None,
        }
    }

    #[tokio::test]
    async fn a_tunnel_runs_over_a_carrier_that_javascript_owns() {
        let machine = generate_attach_identity();
        let (carrier, serving) = carrier_to(&machine, "rtc-session");
        let dir = tempfile::tempdir().expect("temp");
        let tunnel = Tunnel::open_over(
            dir.path(),
            &channel_params(machine.public_key.clone()),
            Arc::clone(&carrier) as Arc<dyn ByteCarrier>,
            WAIT,
        )
        .await
        .expect("open");
        let payload = vec![0x5a; 70_000];
        tunnel.write_all(&payload).await.expect("write");
        assert_eq!(read_exactly(&tunnel, payload.len()).await, payload);
        // The proven key is pinned, whatever route proved it.
        assert_eq!(
            attach_bridge::check_pin(dir.path(), "m1", "1", "another key"),
            Err(BridgeError::MachineKeyChanged)
        );

        tunnel.shut_down().await;
        assert_eq!(carrier.closes.load(Ordering::SeqCst), 1);
        drop(carrier);
        serving.await.expect("the machine sees the end");
    }

    /// A machine that does not hold the pinned key. It records every message the phone sends and
    /// answers the first one with `answer`, or hangs up.
    async fn impostor(answer: Option<Vec<u8>>) -> (SocketAddr, oneshot::Receiver<Vec<Vec<u8>>>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (done, recorded) = oneshot::channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut socket = tokio_tungstenite::accept_async(tcp).await.expect("upgrade");
            let mut messages = Vec::new();
            while let Some(Ok(message)) = socket.next().await {
                let Message::Binary(bytes) = message else {
                    continue;
                };
                messages.push(bytes.to_vec());
                if messages.len() == 1 {
                    match &answer {
                        Some(answer) => {
                            let _ = socket.send(Message::Binary(answer.clone().into())).await;
                        }
                        None => {
                            let _ = socket.close(None).await;
                        }
                    }
                }
            }
            let _ = done.send(messages);
        });
        (addr, recorded)
    }

    #[tokio::test]
    async fn a_wrong_host_key_is_a_typed_error_and_no_application_byte_is_sent() {
        let forged = [&96u32.to_be_bytes()[..], &[7u8; 96]].concat();
        for (answer, expected) in [
            (None, BridgeError::Unreachable),
            (Some(forged), BridgeError::MachineKeyChanged),
        ] {
            let (addr, recorded) = impostor(answer).await;
            let dir = tempfile::tempdir().expect("temp");
            let pinned = generate_attach_identity().public_key;
            let refused = Tunnel::open(dir.path(), &direct(addr, pinned), WAIT).await;
            assert_eq!(refused.err(), Some(expected));

            // Only message 1 of the handshake ever left the phone.
            let messages = recorded.await.expect("recorded");
            let lengths: Vec<usize> = messages.iter().map(Vec::len).collect();
            assert_eq!(lengths, [HANDSHAKE_MESSAGE]);
            // The unproven key is not pinned either.
            assert_eq!(
                attach_bridge::check_pin(dir.path(), "m1", "1", "another key"),
                Ok(())
            );
        }
    }

    #[tokio::test]
    async fn a_key_other_than_the_pinned_one_is_refused_before_any_byte() {
        let dir = tempfile::tempdir().expect("temp");
        attach_bridge::record_pin(dir.path(), "m1", "1", "the pinned key").expect("pin");
        let machine = generate_attach_identity();
        let connections = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let counted = Arc::clone(&connections);
        let accepting = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        let refused =
            Tunnel::open(dir.path(), &direct(addr, machine.public_key.clone()), WAIT).await;
        assert_eq!(refused.err(), Some(BridgeError::MachineKeyChanged));

        let (carrier, _serving) = carrier_to(&machine, "rtc-session");
        let refused = Tunnel::open_over(
            dir.path(),
            &channel_params(machine.public_key),
            Arc::clone(&carrier) as Arc<dyn ByteCarrier>,
            WAIT,
        )
        .await;
        assert_eq!(refused.err(), Some(BridgeError::MachineKeyChanged));
        assert_eq!(carrier.closes.load(Ordering::SeqCst), 1);

        // A connection made after both refusals is the first one the listener sees.
        tokio::net::TcpStream::connect(addr).await.expect("connect");
        while connections.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        accepting.abort();
    }
}
