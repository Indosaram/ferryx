//! The decrypted byte stream to one machine, for the account tunnel of the JavaScript app.
//!
//! Rust runs the Noise IK handshake over every route and hands out plaintext only after the
//! machine proved its pinned key. Over a relay or a direct route it also dials the socket. A
//! WebRTC data channel belongs to JavaScript, which lends its ciphertext as a [`ByteCarrier`].

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, LazyLock, PoisonError, Weak};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_attach_core::{AttachIdentity, AttachInitiator, SecureStream};
use futures_util::future::{select, AbortHandle, Abortable};
use futures_util::FutureExt as _;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;

use crate::attach_bridge::{
    self, BridgeError, SecureReader, SecureWriter, StreamParams, TunnelStream,
};
use crate::runtime;

/// Bytes buffered per direction between a carrier and the handshake.
const CARRIER_BUFFER: usize = 256 * 1024;
/// How long a closing tunnel waits for the socket to take its close frame.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Each carrier gets a thread of its own, because a foreign call can block for as long as the
/// JavaScript thread does, or for ever once the JavaScript runtime was torn down with the call
/// pending. Such a thread cannot be taken back, so a new carrier simply gets a new one, up to this
/// many threads alive at once, open tunnels and lost ones together. Past it, a carrier is refused
/// as `Unreachable` until a thread ends or the app restarts.
const MAX_CARRIER_THREADS: usize = 32;
static CARRIER_THREADS: AtomicUsize = AtomicUsize::new(0);

/// Gives the thread's place back, also when foreign code panics.
struct ThreadSlot;

impl ThreadSlot {
    fn take() -> Option<Self> {
        if CARRIER_THREADS.fetch_add(1, Ordering::SeqCst) < MAX_CARRIER_THREADS {
            return Some(Self);
        }
        CARRIER_THREADS.fetch_sub(1, Ordering::SeqCst);
        None
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        CARRIER_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Closes and drops the carriers that got no thread, on one more thread: both are foreign calls. A
/// carrier that does not fit its queue is leaked rather than touched on a runtime worker.
static REFUSED: LazyLock<std_mpsc::SyncSender<Arc<dyn ByteCarrier>>> = LazyLock::new(|| {
    let (sender, carriers) = std_mpsc::sync_channel::<Arc<dyn ByteCarrier>>(MAX_CARRIER_THREADS);
    // Without the thread the channel is disconnected and every refused carrier is leaked.
    let _ = std::thread::Builder::new()
        .name("ferryx-carrier-refused".into())
        .spawn(move || {
            for carrier in carriers {
                let _ = catch_unwind(AssertUnwindSafe(move || carrier.close()));
            }
        });
    sender
});

fn refuse(carrier: Arc<dyn ByteCarrier>) {
    if let Err(
        std_mpsc::TrySendError::Full(carrier) | std_mpsc::TrySendError::Disconnected(carrier),
    ) = REFUSED.try_send(carrier)
    {
        std::mem::forget(carrier);
    }
}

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
/// cut or join the bytes anywhere. Calls arrive on threads of their own, one at a time for one
/// carrier, and may block without holding up anything but other carriers.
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
///
/// `None` from a read means the peer ended the transport. A relay can still cut it between two
/// frames and look the same, so a caller that must detect truncation needs HTTP lengths or mux
/// framing.
#[derive(uniffi::Object)]
pub struct Tunnel {
    /// Filled by [`receive`], so a read that is abandoned takes nothing with it.
    incoming: Mutex<Incoming>,
    ends: Arc<Ends>,
}

struct Incoming {
    chunks: mpsc::Receiver<Result<Vec<u8>, BridgeError>>,
    /// The error the stream ended with; every later read returns it again.
    failed: Option<BridgeError>,
}

/// One queued write and where its result goes.
type Write = (Vec<u8>, oneshot::Sender<Result<(), BridgeError>>);

/// What ending a tunnel releases. Dropping it blocks nothing.
struct Ends {
    /// The queue of [`transmit`]; `None` once no more writes are taken.
    writes: std::sync::Mutex<Option<mpsc::UnboundedSender<Write>>>,
    transmitting: Mutex<Option<JoinHandle<()>>>,
    carrier: Mutex<Option<CarrierLink>>,
    closed: watch::Sender<bool>,
}

impl Ends {
    /// Ends the writing side, then gives the carrier a moment to take what is left and close.
    async fn release(&self) {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut transmitting) = self.transmitting.lock().await.take() {
            if tokio::time::timeout(CLOSE_WAIT, &mut transmitting)
                .await
                .is_err()
            {
                transmitting.abort();
            }
        }
        if let Some(mut link) = self.carrier.lock().await.take() {
            let _ = tokio::time::timeout(CLOSE_WAIT, &mut link.closed).await;
        }
    }
}

/// Sends the queued writes one after the other, then ends the writing side. Stops at the first
/// failure, which leaves half a frame behind, and when the tunnel is closed or dropped.
async fn transmit(
    mut writer: SecureWriter<WriteHalf<BoxedTransport>>,
    mut writes: mpsc::UnboundedReceiver<Write>,
    mut closed: watch::Receiver<bool>,
) {
    let pump = async {
        while let Some((bytes, done)) = writes.recv().await {
            let result = writer.write(&bytes).await;
            let failed = result.is_err();
            let _ = done.send(result);
            if failed {
                break;
            }
        }
    };
    tokio::select! {
        biased;
        _ = closed.wait_for(|closed| *closed) => {}
        () = pump => {}
    }
    let _ = tokio::time::timeout(CLOSE_WAIT, writer.shutdown()).await;
}

/// Reads one chunk ahead of the caller until the stream ends or fails, then releases the tunnel;
/// stops once the tunnel is closed or dropped.
async fn receive(
    mut reader: SecureReader<ReadHalf<BoxedTransport>>,
    chunks: mpsc::Sender<Result<Vec<u8>, BridgeError>>,
    mut closed: watch::Receiver<bool>,
    cut: Arc<AtomicBool>,
    ends: Weak<Ends>,
) {
    let pump = async move {
        loop {
            let error = match reader.read().await {
                Ok(Some(bytes)) => {
                    if chunks.send(Ok(bytes)).await.is_err() {
                        break;
                    }
                    continue;
                }
                // A failed carrier or an abnormal close between two frames looks like an end.
                Ok(None) if !cut.load(Ordering::SeqCst) => break,
                Ok(None) => BridgeError::Unreachable,
                // The key was proven by the handshake: this is a damaged stream, not a new key.
                Err(BridgeError::MachineKeyChanged) => BridgeError::Unreachable,
                Err(error) => error,
            };
            let _ = chunks.send(Err(error)).await;
            break;
        }
    };
    tokio::select! {
        biased;
        _ = closed.wait_for(|closed| *closed) => return,
        () = pump => {}
    }
    if let Some(ends) = ends.upgrade() {
        ends.release().await;
    }
}

impl Tunnel {
    /// `cut` says whether the transport ended for another reason than the peer finishing.
    fn over<S>(
        secure: SecureStream<S>,
        carrier: Option<CarrierLink>,
        cut: Arc<AtomicBool>,
    ) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (reader, writer) = attach_bridge::split_secure(SecureStream {
            inner: Box::new(secure.inner) as BoxedTransport,
            transport: secure.transport,
        });
        let (writes, queued) = mpsc::unbounded_channel();
        let closed = watch::Sender::new(false);
        let transmitting = runtime::spawn(transmit(writer, queued, closed.subscribe()));
        let ends = Arc::new(Ends {
            writes: std::sync::Mutex::new(Some(writes)),
            transmitting: Mutex::new(Some(transmitting)),
            carrier: Mutex::new(carrier),
            closed,
        });
        let (sender, chunks) = mpsc::channel(1);
        runtime::spawn(receive(
            reader,
            sender,
            ends.closed.subscribe(),
            cut,
            Arc::downgrade(&ends),
        ));
        Arc::new(Self {
            incoming: Mutex::new(Incoming {
                chunks,
                failed: None,
            }),
            ends,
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
        let cut = secure.inner.cut_flag();
        Ok(Self::over(secure, None, cut))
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
        let cut = Arc::clone(&link.failed);
        Ok(Self::over(secure, Some(link), cut))
    }

    /// Closes a carrier no tunnel is going to be opened over.
    pub(crate) fn discard(carrier: Arc<dyn ByteCarrier>) {
        drop(CarrierLink::over(carrier));
    }

    /// The next plaintext, or `None` once the peer ended the stream. An error is final. Safe to
    /// abandon.
    pub async fn read_next(&self) -> Result<Option<Vec<u8>>, BridgeError> {
        let mut closed = self.ends.closed.subscribe();
        let next = async {
            let mut incoming = self.incoming.lock().await;
            if let Some(error) = incoming.failed {
                return Err(error);
            }
            let next = incoming.chunks.recv().await.transpose();
            incoming.failed = next.as_ref().err().copied();
            next
        };
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => Err(BridgeError::Unreachable),
            result = next => result,
        }
    }

    /// Queues `bytes` at once, so writes go out in the order of these calls, and resolves when the
    /// transport has taken them. Abandoning the result does not take the bytes back. The queue has
    /// no limit: on a stalled link, writes nobody awaits are bounded only by the caller.
    pub fn write_all(
        &self,
        bytes: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<(), BridgeError>> + Send + 'static {
        let (done, result) = oneshot::channel();
        if let Some(writes) = self
            .ends
            .writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            // A refused write is dropped with `done`, which the caller sees below.
            let _ = writes.send((bytes, done));
        }
        async move { result.await.unwrap_or(Err(BridgeError::Unreachable)) }
    }

    /// Ends the stream and drops the socket. Pending reads and writes fail.
    pub async fn shut_down(&self) {
        self.ends.closed.send_replace(true);
        self.ends.release().await;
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

/// The task that moves bytes between a carrier and the byte stream a handshake runs on, and then
/// closes the carrier. Dropping the link only asks it to stop, so no caller waits on foreign code.
struct CarrierLink {
    stop: AbortHandle,
    /// Resolves once the carrier's `close` returned.
    closed: oneshot::Receiver<()>,
    /// Set before the stream sees the end of a carrier that failed.
    failed: Arc<AtomicBool>,
}

impl CarrierLink {
    fn over(carrier: Arc<dyn ByteCarrier>) -> (Self, DuplexStream) {
        let (local, remote) = tokio::io::duplex(CARRIER_BUFFER);
        let (mut outgoing, mut incoming) = tokio::io::split(remote);
        let (stop, stopped) = AbortHandle::new_pair();
        let (done, closed) = oneshot::channel();
        let failed = Arc::new(AtomicBool::new(false));
        let broke = Arc::clone(&failed);
        let run = move |carrier: Arc<dyn ByteCarrier>, slot: ThreadSlot| async move {
            let pumps = async {
                let receiving = pin!(async {
                    loop {
                        match carrier.receive().await {
                            Ok(Some(bytes)) => {
                                if incoming.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(_) => {
                                broke.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                    let _ = incoming.shutdown().await;
                });
                // Ends once the writing side is shut down and everything written was sent.
                let sending = pin!(async {
                    let mut buffer = vec![0u8; 64 * 1024];
                    while let Ok(count) = outgoing.read(&mut buffer).await {
                        if count == 0 {
                            break;
                        }
                        if carrier.send(buffer[..count].to_vec()).await.is_err() {
                            broke.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                });
                select(receiving, sending).await;
            };
            let outcome = AssertUnwindSafe(Abortable::new(pumps, stopped))
                .catch_unwind()
                .await;
            if outcome.is_err() {
                broke.store(true, Ordering::SeqCst);
            }
            // The stream sees its end now, even if `close` never returns.
            drop((incoming, outgoing));
            // A foreign exception here must not take the thread with it.
            let _ = catch_unwind(AssertUnwindSafe(|| carrier.close()));
            drop(carrier);
            drop(slot);
            let _ = done.send(());
        };
        match ThreadSlot::take() {
            Some(slot) => {
                // A spawn failure drops the closure, which ends the stream like a failed carrier.
                let spawned = std::thread::Builder::new()
                    .name("ferryx-carrier".into())
                    .spawn(move || runtime::block_on(run(carrier, slot)));
                if spawned.is_err() {
                    failed.store(true, Ordering::SeqCst);
                }
            }
            None => {
                failed.store(true, Ordering::SeqCst);
                refuse(carrier);
            }
        }
        (
            Self {
                stop,
                closed,
                failed,
            },
            local,
        )
    }
}

impl Drop for CarrierLink {
    fn drop(&mut self) {
        self.stop.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ferryx_attach_core::crypto::MAX_ATTACH_PLAINTEXT;
    use ferryx_attach_core::WebSocketByteStream;
    use ferryx_attach_core::{generate_attach_identity, AttachResponder};
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::{mpsc, oneshot};
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::attach_bridge::{test_machine, DIRECT_ATTACH_SESSION_ID};
    use crate::preview_proxy::{
        validate_preview_target, PreviewConfig, PreviewError, PreviewRegistry, UpstreamDialer,
        UpstreamFuture, ENTER_PATH,
    };

    /// The most threads foreign carrier calls may ever hold.
    const CARRIER_THREADS_LIMIT: usize = MAX_CARRIER_THREADS;

    const WAIT: Duration = Duration::from_secs(10);
    /// The carrier threads are shared by the process: the test that ties all of them up runs alone.
    static CARRIER_THREADS_IN_USE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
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
            tunnel.write_all(payload.clone()),
            read_exactly(&tunnel, payload.len())
        );
        assert_eq!(written, Ok(()));
        assert_eq!(echoed, payload);

        // Closing ends a read that is already waiting, and everything after it.
        let (waiting, ()) = tokio::join!(tunnel.read_next(), tunnel.shut_down());
        assert_eq!(waiting, Err(BridgeError::Unreachable));
        assert_eq!(
            tunnel.write_all(b"late".to_vec()).await,
            Err(BridgeError::Unreachable)
        );
    }

    /// A data channel as JavaScript would lend it, cutting every message small.
    struct ChannelCarrier {
        incoming: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
        outgoing: mpsc::UnboundedSender<Vec<u8>>,
        closes: AtomicUsize,
        closed: tokio::sync::Notify,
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
            self.closed.notify_one();
        }
    }

    /// The machine's end of a data channel: the real responder over the same two queues.
    fn carrier_to(
        machine: &AttachIdentity,
        session_id: &str,
    ) -> (Arc<ChannelCarrier>, tokio::task::JoinHandle<()>) {
        carrier_serving(machine, session_id, |secure| {
            echo(attach_bridge::secure_byte_stream(secure))
        })
    }

    /// As [`carrier_to`], with what the machine does after the handshake.
    fn carrier_serving<F>(
        machine: &AttachIdentity,
        session_id: &str,
        serve: impl FnOnce(SecureStream<DuplexStream>) -> F + Send + 'static,
    ) -> (Arc<ChannelCarrier>, tokio::task::JoinHandle<()>)
    where
        F: std::future::Future<Output = ()> + Send,
    {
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
                serve(secure).await;
            }
        });
        let carrier = Arc::new(ChannelCarrier {
            incoming: Mutex::new(incoming),
            outgoing,
            closes: AtomicUsize::new(0),
            closed: tokio::sync::Notify::new(),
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
        let _threads = CARRIER_THREADS_IN_USE.read().await;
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
        tunnel.write_all(payload.clone()).await.expect("write");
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

    /// The mux reads one of its frames from each sealed message. Its largest one is 32 KiB of data
    /// behind a header of five bytes, and it must not be cut.
    #[tokio::test]
    async fn a_write_that_fits_one_sealed_message_is_sent_as_one() {
        let _threads = CARRIER_THREADS_IN_USE.read().await;
        let machine = generate_attach_identity();
        let (sizes, mut received) = mpsc::unbounded_channel();
        let (carrier, _serving) = carrier_serving(&machine, "rtc-session", |secure| async move {
            let (mut reader, _writer) = attach_bridge::split_secure(secure);
            while let Ok(Some(plaintext)) = reader.read().await {
                let _ = sizes.send(plaintext.len());
            }
        });
        let dir = tempfile::tempdir().expect("temp");
        let tunnel = open_channel(dir.path(), &machine.public_key, carrier).await;
        let writes = [
            5,
            32 * 1024 + 5,
            MAX_ATTACH_PLAINTEXT,
            MAX_ATTACH_PLAINTEXT + 1,
        ];
        for size in writes {
            tunnel.write_all(vec![1; size]).await.expect("write");
        }
        tunnel.shut_down().await;
        let mut seen = Vec::new();
        while let Some(size) = received.recv().await {
            seen.push(size);
        }
        assert_eq!(
            seen,
            [
                5,
                32 * 1024 + 5,
                MAX_ATTACH_PLAINTEXT,
                MAX_ATTACH_PLAINTEXT,
                1
            ]
        );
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
        let _threads = CARRIER_THREADS_IN_USE.read().await;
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
        tokio::time::timeout(WAIT, carrier.closed.notified())
            .await
            .expect("the refused carrier is closed");
        assert_eq!(carrier.closes.load(Ordering::SeqCst), 1);

        // A connection made after both refusals is the first one the listener sees.
        tokio::net::TcpStream::connect(addr).await.expect("connect");
        while connections.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        accepting.abort();
    }

    async fn open_channel(dir: &Path, key: &str, carrier: Arc<dyn ByteCarrier>) -> Arc<Tunnel> {
        Tunnel::open_over(dir, &channel_params(key.into()), carrier, WAIT)
            .await
            .expect("open")
    }

    #[tokio::test]
    async fn an_abandoned_read_loses_no_byte() {
        let _threads = CARRIER_THREADS_IN_USE.read().await;
        let machine = generate_attach_identity();
        let (carrier, _serving) = carrier_to(&machine, "rtc-session");
        let dir = tempfile::tempdir().expect("temp");
        let tunnel = open_channel(dir.path(), &machine.public_key, carrier).await;
        let mut abandoned = Box::pin(Arc::clone(&tunnel).read());
        assert!(futures_util::poll!(abandoned.as_mut()).is_pending());
        drop(abandoned);

        let payload: Vec<u8> = (0..100_000u32).map(|index| index as u8).collect();
        tunnel.write_all(payload.clone()).await.expect("write");
        let echoed = tokio::time::timeout(WAIT, async {
            let mut bytes = Vec::new();
            while bytes.len() < payload.len() {
                let next = Arc::clone(&tunnel).read().await;
                bytes.extend(next.expect("read").expect("open"));
            }
            bytes
        })
        .await
        .expect("no byte went to the abandoned read");
        assert_eq!(echoed, payload);
    }

    #[tokio::test]
    async fn the_carrier_is_closed_when_the_stream_ends_or_fails() {
        let _threads = CARRIER_THREADS_IN_USE.read().await;
        // A frame that does not decrypt.
        let forged = [&20u32.to_be_bytes()[..], &[7u8; 20]].concat();
        for (last_words, expected) in [
            (Vec::new(), Ok(None)),
            (forged, Err(BridgeError::Unreachable)),
        ] {
            let machine = generate_attach_identity();
            let (carrier, _serving) =
                carrier_serving(&machine, "rtc-session", |mut secure| async move {
                    let _ = secure.inner.write_all(&last_words).await;
                    if last_words.is_empty() {
                        let _ = secure.inner.shutdown().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                });
            let dir = tempfile::tempdir().expect("temp");
            let tunnel = open_channel(
                dir.path(),
                &machine.public_key,
                Arc::clone(&carrier) as Arc<dyn ByteCarrier>,
            )
            .await;
            assert_eq!(tunnel.read_next().await, expected);
            assert_eq!(tunnel.read_next().await, expected, "the end is sticky");
            tokio::time::timeout(WAIT, carrier.closed.notified())
                .await
                .expect("the carrier is closed while the tunnel is still held");
            assert_eq!(carrier.closes.load(Ordering::SeqCst), 1);
        }
    }

    /// Holds every thread that reaches it until opened.
    #[derive(Default)]
    struct Gate {
        open: std::sync::Mutex<bool>,
        opened: std::sync::Condvar,
        /// The threads that were held.
        held: std::sync::Mutex<std::collections::HashMap<std::thread::ThreadId, String>>,
    }

    impl Gate {
        fn hold(&self) {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or_default().to_string();
            self.held.lock().expect("held").insert(thread.id(), name);
            let open = self.open.lock().expect("gate");
            drop(self.opened.wait_while(open, |open| !*open).expect("gate"));
        }

        fn open(&self) {
            *self.open.lock().expect("gate") = true;
            self.opened.notify_all();
        }

        fn is_open(&self) -> bool {
            *self.open.lock().expect("gate")
        }
    }

    /// A carrier whose foreign calls block their thread, as a synchronous call into a JavaScript
    /// thread that never answers would.
    struct StuckCarrier {
        inner: Arc<ChannelCarrier>,
        gate: Arc<Gate>,
        stuck: std::sync::atomic::AtomicBool,
    }

    impl StuckCarrier {
        fn hold_if_stuck(&self) {
            if self.stuck.load(Ordering::SeqCst) {
                self.gate.hold();
            }
        }
    }

    #[async_trait::async_trait]
    impl ByteCarrier for StuckCarrier {
        async fn receive(&self) -> Result<Option<Vec<u8>>, CarrierError> {
            self.hold_if_stuck();
            self.inner.receive().await
        }

        async fn send(&self, bytes: Vec<u8>) -> Result<(), CarrierError> {
            self.hold_if_stuck();
            self.inner.send(bytes).await
        }

        fn close(&self) {
            self.hold_if_stuck();
            self.inner.close();
        }
    }

    struct NoUpstream;

    impl UpstreamDialer for NoUpstream {
        fn dial(&self) -> UpstreamFuture {
            Box::pin(async { Err(PreviewError::TargetNotLoopback.into()) })
        }
    }

    #[tokio::test]
    async fn a_carrier_that_blocks_forever_holds_nothing_else_up() {
        let _threads = CARRIER_THREADS_IN_USE.write().await;
        let gate = Arc::new(Gate::default());
        // Ends the test instead of hanging it when something waits on a stuck carrier.
        let (finished, watched) = std::sync::mpsc::channel::<()>();
        let guard = Arc::clone(&gate);
        let watchdog = std::thread::spawn(move || {
            let _ = watched.recv_timeout(6 * WAIT);
            guard.open();
        });
        let machine = generate_attach_identity();
        let dir = tempfile::tempdir().expect("temp");
        let stuck = |stuck: bool| {
            let (inner, _serving) = carrier_to(&machine, "rtc-session");
            Arc::new(StuckCarrier {
                inner,
                gate: Arc::clone(&gate),
                stuck: stuck.into(),
            })
        };

        // Dropping a tunnel returns although closing its carrier never does.
        let carrier = stuck(false);
        let tunnel = open_channel(
            dir.path(),
            &machine.public_key,
            Arc::clone(&carrier) as Arc<dyn ByteCarrier>,
        )
        .await;
        carrier.stuck.store(true, Ordering::SeqCst);
        drop(tunnel);
        assert!(!gate.is_open(), "drop waited for the carrier");

        // Another carrier tunnel still works.
        let (other, _serving) = carrier_to(&machine, "rtc-session");
        let other = open_channel(dir.path(), &machine.public_key, other).await;
        other
            .write_all(b"still here".to_vec())
            .await
            .expect("write");
        assert_eq!(read_exactly(&other, 10).await, b"still here");

        // A hundred stuck tunnels each end at their handshake timeout.
        for _ in 0..100 {
            let refused = Tunnel::open_over(
                dir.path(),
                &channel_params(machine.public_key.clone()),
                stuck(true),
                Duration::from_millis(20),
            )
            .await;
            // Past the cap a carrier is refused at once.
            assert!(matches!(
                refused.err(),
                Some(BridgeError::Timeout | BridgeError::Unreachable)
            ));
        }
        assert!(!gate.is_open(), "something waited for a stuck carrier");
        let held: Vec<String> = gate.held.lock().expect("held").values().cloned().collect();
        assert!(
            !held.is_empty() && held.len() <= CARRIER_THREADS_LIMIT,
            "{held:?}"
        );
        assert!(held.iter().all(|name| name != "ferryx-core"), "{held:?}");

        // The shared runtime still runs timers, direct tunnels and loopback proxies.
        let addr = test_machine::spawn(machine.clone(), "m1", "1", echo).await;
        let params = direct(addr, machine.public_key.clone());
        let pins = dir.path().to_path_buf();
        let shared = runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let direct = Tunnel::open(&pins, &params, WAIT).await.expect("direct");
            direct.write_all(b"direct".to_vec()).await.expect("write");
            assert_eq!(read_exactly(&direct, 6).await, b"direct");

            let registry = Arc::new(PreviewRegistry::default());
            let target = validate_preview_target("127.0.0.1", 5173).expect("target");
            let dialer = Arc::new(NoUpstream);
            let started = registry
                .start(
                    "site".into(),
                    target,
                    dialer,
                    None,
                    PreviewConfig::default(),
                )
                .await
                .expect("proxy");
            let port = started.port;
            let mut browser = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect");
            let request = format!("GET {ENTER_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
            browser.write_all(request.as_bytes()).await.expect("write");
            let mut status = [0u8; 12];
            browser.read_exact(&mut status).await.expect("answer");
            assert_eq!(&status, b"HTTP/1.1 200");
            assert!(registry.stop("site").await);
        });
        tokio::time::timeout(WAIT, shared)
            .await
            .expect("the shared runtime is not held up")
            .expect("shared work");
        assert!(!gate.is_open(), "something waited for a stuck carrier");

        finished.send(()).expect("watchdog");
        watchdog.join().expect("watchdog");
    }

    /// A data channel that can be made to fail between two frames.
    struct BreakingCarrier {
        inner: Arc<ChannelCarrier>,
        broken: tokio::sync::watch::Sender<bool>,
    }

    #[async_trait::async_trait]
    impl ByteCarrier for BreakingCarrier {
        async fn receive(&self) -> Result<Option<Vec<u8>>, CarrierError> {
            let mut broken = self.broken.subscribe();
            tokio::select! {
                biased;
                _ = broken.wait_for(|broken| *broken) => Err(CarrierError::Failed {
                    message: "broke".into(),
                }),
                bytes = self.inner.receive() => bytes,
            }
        }

        async fn send(&self, bytes: Vec<u8>) -> Result<(), CarrierError> {
            if *self.broken.borrow() {
                return Err(CarrierError::Failed {
                    message: "broke".into(),
                });
            }
            self.inner.send(bytes).await
        }

        fn close(&self) {
            self.inner.close();
        }
    }

    #[tokio::test]
    async fn a_failed_carrier_is_never_a_finished_stream() {
        let _threads = CARRIER_THREADS_IN_USE.read().await;
        for by_send in [false, true] {
            let machine = generate_attach_identity();
            let (inner, _serving) = carrier_to(&machine, "rtc-session");
            let carrier = Arc::new(BreakingCarrier {
                inner,
                broken: tokio::sync::watch::Sender::new(false),
            });
            let dir = tempfile::tempdir().expect("temp");
            let tunnel = open_channel(
                dir.path(),
                &machine.public_key,
                Arc::clone(&carrier) as Arc<dyn ByteCarrier>,
            )
            .await;
            if by_send {
                // Only `send` sees it: `receive` is already waiting and is not woken.
                carrier.broken.send_if_modified(|broken| {
                    *broken = true;
                    false
                });
                let _ = tunnel.write_all(b"lost".to_vec()).await;
            } else {
                carrier.broken.send_replace(true);
            }
            for _ in 0..3 {
                let next = tokio::time::timeout(WAIT, tunnel.read_next())
                    .await
                    .expect("the failure ends the read");
                assert_eq!(next, Err(BridgeError::Unreachable), "by_send={by_send}");
            }
        }
    }

    #[tokio::test]
    async fn overlapping_writes_arrive_in_call_order() {
        let _threads = CARRIER_THREADS_IN_USE.read().await;
        let machine = generate_attach_identity();
        let (carrier, _serving) = carrier_to(&machine, "rtc-session");
        let dir = tempfile::tempdir().expect("temp");
        let tunnel = open_channel(dir.path(), &machine.public_key, carrier).await;
        let mut expected = Vec::new();
        let mut pending = Vec::new();
        for index in 0..300u32 {
            let bytes = index.to_be_bytes().repeat(1 + (index as usize % 7) * 100);
            expected.extend_from_slice(&bytes);
            let mut write = Box::pin(Arc::clone(&tunnel).write(bytes));
            let first = futures_util::poll!(write.as_mut());
            // Every third caller gives up: what it wrote still goes out, in its place.
            if first.is_pending() && index % 3 != 0 {
                pending.push(write);
            }
        }
        let (written, echoed) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                futures_util::future::join_all(pending),
                read_exactly(&tunnel, expected.len())
            )
        })
        .await
        .expect("all echoed");
        assert!(written.iter().all(Result::is_ok));
        assert!(echoed == expected, "reordered");
    }

    #[tokio::test]
    async fn carriers_stuck_in_a_dead_runtime_do_not_stop_new_ones() {
        let _threads = CARRIER_THREADS_IN_USE.write().await;
        let gate = Arc::new(Gate::default());
        let machine = generate_attach_identity();
        let dir = tempfile::tempdir().expect("temp");
        for _ in 0..8 {
            let (inner, _serving) = carrier_to(&machine, "rtc-session");
            let carrier = Arc::new(StuckCarrier {
                inner,
                gate: Arc::clone(&gate),
                stuck: true.into(),
            });
            let _ = Tunnel::open_over(
                dir.path(),
                &channel_params(machine.public_key.clone()),
                carrier,
                Duration::from_millis(20),
            )
            .await;
        }
        let (carrier, _serving) = carrier_to(&machine, "rtc-session");
        let opened = Tunnel::open_over(
            dir.path(),
            &channel_params(machine.public_key.clone()),
            carrier,
            Duration::from_secs(2),
        )
        .await;
        gate.open();
        assert_eq!(opened.err(), None);
    }

    /// A machine that echoes once and then closes its socket with `code`, as the relay does.
    async fn closing_machine(machine: AttachIdentity, code: Option<CloseCode>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let socket = tokio_tungstenite::accept_async(tcp).await.expect("upgrade");
            let responder =
                AttachResponder::new(&machine, "m1", DIRECT_ATTACH_SESSION_ID, "1").expect("key");
            let (secure, _) = responder
                .accept(WebSocketByteStream::new(socket), |_| true)
                .await
                .expect("handshake");
            let mut socket = secure.inner.into_inner();
            let frame = code.map(|code| CloseFrame {
                code,
                reason: "".into(),
            });
            let _ = socket.close(frame).await;
            while let Some(Ok(_)) = socket.next().await {}
        });
        addr
    }

    #[tokio::test]
    async fn only_a_normal_or_code_less_close_ends_the_stream() {
        let _threads = CARRIER_THREADS_IN_USE.read().await;
        for (code, expected) in [
            (Some(CloseCode::Normal), Ok(None)),
            (None, Ok(None)),
            (Some(CloseCode::Away), Err(BridgeError::Unreachable)),
            (Some(CloseCode::Policy), Err(BridgeError::Unreachable)),
        ] {
            let machine = generate_attach_identity();
            let addr = closing_machine(machine.clone(), code).await;
            let dir = tempfile::tempdir().expect("temp");
            let tunnel = Tunnel::open(dir.path(), &direct(addr, machine.public_key), WAIT)
                .await
                .expect("open");
            for _ in 0..2 {
                let next = tokio::time::timeout(WAIT, tunnel.read_next())
                    .await
                    .expect("the close ends the read");
                assert_eq!(next, expected, "{code:?}");
            }
        }
    }
}
