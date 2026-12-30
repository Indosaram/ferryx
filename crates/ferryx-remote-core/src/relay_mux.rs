//! Multiplexes many gateway streams over one encrypted attach session.
//!
//! Both relay opaque sessions (`remote/relay_client.rs`) and direct/SSH-forwarded attach sessions
//! (`remote/attach_router.rs`) pass their completed `SecureStream` through
//! `session_transport::serve_resumable_gateway` (WebRTC, which offers no FXMUX2, through
//! `serve_secure_gateway`). If the first decrypted frame equals
//! [`RELAY_MUX_HELLO`], the daemon answers [`RELAY_MUX_HELLO_OK`] and runs [`serve_mux`], opening
//! a fresh loopback TCP connection to the local gateway for each mux channel. Any other first
//! frame is treated as a legacy single-stream HTTP/1.1 connection and proxied unchanged.
//!
//! A first frame starting with [`RELAY_MUX_RESUME_HELLO`] (FXMUX2) asks for a mux that outlives
//! the attach session: it runs on a resumable stream ([`ResumePipe`]) which one attach session
//! after another carries (relay-path-quality D8, D9).
//!
//! Wire format of one mux frame, which is one Noise message under FXMUX1 and follows a
//! `u32 BE` length on the resumable stream under FXMUX2:
//!
//! ```text
//! u32 BE channel_id | u8 kind | payload
//! ```
//!
//! Channel 0 carries `Ping` / `Pong` keepalives; channels >= 1 carry independent bidirectional
//! byte streams (`Open`, `Data`, `Close`). Outbound `Data` payloads are chunked to
//! [`RELAY_MUX_SEGMENT`] (32 KiB, well under `MAX_ATTACH_FRAME = 65519`) and served round-robin
//! across active channels so one busy terminal cannot stall another pane's input or HTTP RPC.

use crate::attached_via::DialedVia;
use crate::resume_pipe::{
    is_valid_resume_id, Attachment, AttachmentExit, ResumeIo, ResumeOwner, ResumePipe,
    ResumeRefusal, ResumeRegistry, ResumeState,
};
use crate::session_transport::proxy_secure_to_gateway;
use ferryx_attach_core::crypto::{read_frame_or_end, AttachError, SecureStream, MAX_ATTACH_FRAME};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::{broadcast, mpsc, watch, Notify};
use tokio::task::JoinHandle;

pub const RELAY_MUX_HELLO: &[u8] = b"FXMUX1\r\n";
pub const RELAY_MUX_HELLO_OK: &[u8] = b"FXMUX1OK\r\n";
/// FXMUX2 hello prefix: it is followed by the [`ResumeOp`] byte and the 32-digit stream id.
pub const RELAY_MUX_RESUME_HELLO: &[u8] = b"FXMUX2\r\n";
pub const RELAY_MUX_RESUME_OK: &[u8] = b"FXMUX2OK\r\n";
/// FXMUX2 refusal prefix: it is followed by the [`ResumeDenial`] byte.
pub const RELAY_MUX_RESUME_NO: &[u8] = b"FXMUX2NO\r\n";
/// Plaintext in flight between an attach session and the resumable stream it carries. Small, so a
/// keystroke does not queue behind bulk output here (D13).
const RESUME_SPLICE_BUFFER: usize = 32 * 1024;
/// How long a finished attachment may take to push its last frames onto the network.
const RESUME_FLUSH_LIMIT: Duration = Duration::from_secs(1);
pub const RELAY_MUX_SEGMENT: usize = 32 * 1024;
pub const RELAY_MUX_MAX_CHANNELS: usize = 1024;
pub const RELAY_MUX_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub const RELAY_MUX_PING_INTERVAL: Duration = Duration::from_secs(15);
pub const RELAY_MUX_SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// Grace window after an explicit network-change reprobe (`probe_liveness_now`) before a
/// silent mux is marked dead and evicted.
pub const RELAY_MUX_REPROBE_GRACE: Duration = Duration::from_secs(8);
/// Spacing of the pings one [`RelayMuxClient::measure_rtt`] sends.
pub const RELAY_MUX_PROBE_SPACING: Duration = Duration::from_millis(100);
/// Pongs a measurement may fall behind by before it loses some.
const PONG_BACKLOG: usize = 256;
/// Bytes buffered toward one gateway connection before it counts as behind. A gateway that is
/// behind keeps its channel while it still drains (a large paste into a slow reader); one that
/// takes nothing for `CHANNEL_INBOUND_STALL` has stopped reading and its channel is reset. Below
/// `CHANNEL_INBOUND_MAX` the mux read loop does not wait on it, so Pong and every other channel
/// keep flowing.
const CHANNEL_INBOUND_BUDGET: usize = 4 * 1024 * 1024;
/// Hard per-channel bound on bytes queued toward a gateway. A request larger than this arrives
/// faster than a busy gateway takes it, and the sender is never told to slow down, so at the bound
/// the read loop waits for the gateway to get back under `CHANNEL_INBOUND_BUDGET`, which slows the
/// whole tunnel down. The wait is short: a gateway that does not manage it resets its channel.
const CHANNEL_INBOUND_MAX: usize = 2 * CHANNEL_INBOUND_BUDGET;
/// The longest such wait, far under the peer's `RELAY_MUX_SILENCE_LIMIT`, and the longest part of
/// it in which the gateway takes nothing.
const CHANNEL_DRAIN_LIMIT: Duration = Duration::from_secs(5);
const CHANNEL_DRAIN_STALL: Duration = Duration::from_secs(2);
/// How long a gateway over `CHANNEL_INBOUND_BUDGET` may go without taking any bytes.
const CHANNEL_INBOUND_STALL: Duration = Duration::from_secs(10);
/// Bytes one channel may hold in the outbound queue before its gateway reader waits for the
/// writer to drain them, so a slow relay cannot grow the daemon's memory without bound.
const CHANNEL_OUTBOUND_BUDGET: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MuxKind {
    Open = 1,
    Data = 2,
    Close = 3,
    Ping = 4,
    Pong = 5,
}

impl MuxKind {
    fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Open,
            2 => Self::Data,
            3 => Self::Close,
            4 => Self::Ping,
            5 => Self::Pong,
            _ => return None,
        })
    }
}

pub fn encode_mux_frame(channel: u32, kind: MuxKind, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.extend_from_slice(&channel.to_be_bytes());
    out.push(kind as u8);
    out.extend_from_slice(payload);
    out
}

pub fn decode_mux_frame(bytes: &[u8]) -> Option<(u32, MuxKind, &[u8])> {
    if bytes.len() < 5 {
        return None;
    }
    let channel = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let kind = MuxKind::from_u8(bytes[4])?;
    Some((channel, kind, &bytes[5..]))
}

/// What a FXMUX2 hello asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResumeOp {
    Open = 0,
    Resume = 1,
}

/// Why a host answers `FXMUX2NO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResumeDenial {
    Unknown = 1,
    Limit = 2,
    Disabled = 3,
}

impl From<ResumeRefusal> for ResumeDenial {
    fn from(refusal: ResumeRefusal) -> Self {
        match refusal {
            ResumeRefusal::Unknown => Self::Unknown,
            ResumeRefusal::Limit => Self::Limit,
        }
    }
}

/// The host's answer to a FXMUX2 hello.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeReply {
    Accepted,
    Denied(ResumeDenial),
    /// Anything else: a host without FXMUX2 passed the hello to its HTTP gateway.
    Unsupported,
}

pub fn resume_hello(op: ResumeOp, id: &str) -> Vec<u8> {
    [RELAY_MUX_RESUME_HELLO, &[op as u8][..], id.as_bytes()].concat()
}

fn parse_resume_hello(frame: &[u8]) -> Option<(ResumeOp, &str)> {
    let (&op, id) = frame.strip_prefix(RELAY_MUX_RESUME_HELLO)?.split_first()?;
    let op = match op {
        0 => ResumeOp::Open,
        1 => ResumeOp::Resume,
        _ => return None,
    };
    let id = std::str::from_utf8(id).ok()?;
    is_valid_resume_id(id).then_some((op, id))
}

pub fn parse_resume_reply(frame: &[u8]) -> ResumeReply {
    if frame == RELAY_MUX_RESUME_OK {
        return ResumeReply::Accepted;
    }
    match frame.strip_prefix(RELAY_MUX_RESUME_NO) {
        Some([1]) => ResumeReply::Denied(ResumeDenial::Unknown),
        Some([2]) => ResumeReply::Denied(ResumeDenial::Limit),
        Some([3]) => ResumeReply::Denied(ResumeDenial::Disabled),
        _ => ResumeReply::Unsupported,
    }
}

/// Whether this process offers and serves resumable muxes; `FERRYX_RELAY_MUX_RESUME=0` turns
/// them off.
pub fn mux_resume_enabled() -> bool {
    !matches!(
        std::env::var("FERRYX_RELAY_MUX_RESUME").as_deref(),
        Ok("0" | "false" | "FALSE")
    )
}

/// A gateway connection, whatever type the attach session that dials it produces.
trait GatewayIo: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> GatewayIo for T {}

type GatewayDial = Pin<Box<dyn Future<Output = io::Result<Box<dyn GatewayIo>>> + Send + 'static>>;
type GatewayConnector = Arc<dyn Fn() -> GatewayDial + Send + Sync>;

/// Where each resumable mux dials the gateway. A mux outlives the gateway listener it was opened
/// through (remote access turned off and on may bind another port), so every resuming session
/// replaces the connector.
#[derive(Default)]
pub struct ResumeGateways(Mutex<HashMap<String, watch::Sender<GatewayConnector>>>);

fn gateway_connector<G, F, Fut>(connect_gateway: F) -> GatewayConnector
where
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<G>> + Send + 'static,
{
    Arc::new(move || -> GatewayDial {
        let dial = connect_gateway();
        Box::pin(async move { Ok(Box::new(dial.await?) as Box<dyn GatewayIo>) })
    })
}

/// The resumable streams this process serves and whether it accepts FXMUX2 at all.
pub struct ResumeHost {
    pub streams: ResumeRegistry,
    pub gateways: ResumeGateways,
    pub enabled: bool,
}

impl ResumeHost {
    /// The one of this process, so the registry limits hold across every session (D15).
    pub fn process() -> Arc<Self> {
        static HOST: LazyLock<Arc<ResumeHost>> = LazyLock::new(|| {
            Arc::new(ResumeHost {
                streams: ResumeRegistry::default(),
                gateways: ResumeGateways::default(),
                enabled: mux_resume_enabled(),
            })
        });
        Arc::clone(&HOST)
    }
}

/// An attach session that has taken over a resumable stream.
pub struct SecureAttachment {
    attachment: Attachment<DuplexStream>,
    splice: JoinHandle<Result<(), AttachError>>,
    _splice_abort: AbortOnDrop,
}

impl SecureAttachment {
    /// Exchanges positions over `secure` and takes `pipe` over from its previous attachment,
    /// which keeps serving until then. The stream's bytes are spliced through a small in-memory
    /// pipe, so they cross the session encrypted like any other payload.
    pub async fn attach<S>(
        secure: SecureStream<S>,
        pipe: &ResumePipe,
    ) -> Result<Self, AttachmentExit>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (near, far) = tokio::io::duplex(RESUME_SPLICE_BUFFER);
        let splice = tokio::spawn(proxy_secure_to_gateway(secure, far));
        let splice_abort = AbortOnDrop(splice.abort_handle());
        let attachment = pipe.attach(near).await?;
        Ok(Self {
            attachment,
            splice,
            _splice_abort: splice_abort,
        })
    }

    /// Carries the stream until this session stops doing so. Dropping the future detaches it.
    pub async fn run(mut self) -> AttachmentExit {
        let exit = self.attachment.run().await;
        // The attachment's end of the pipe is closed now; the splice forwards what is left.
        match tokio::time::timeout(RESUME_FLUSH_LIMIT, &mut self.splice).await {
            Ok(Ok(Err(error))) => tracing::debug!(%error, "resume attachment: session ended"),
            Ok(Err(error)) => tracing::warn!(%error, "resume attachment: session task failed"),
            Ok(Ok(Ok(()))) => {}
            Err(_) => tracing::debug!("resume attachment: session did not flush in time"),
        }
        exit
    }
}

/// Answers a FXMUX2 hello and carries the stream it names over this session until the session or
/// the stream ends. The mux itself runs in a task of its own, so ending this session, including by
/// dropping this future, only detaches it.
pub async fn serve_resumable_session<S, G, F, Fut>(
    mut secure: SecureStream<S>,
    hello: &[u8],
    host: &ResumeHost,
    owner: ResumeOwner,
    connect_gateway: F,
) -> Result<(), AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<G>> + Send + 'static,
{
    let opened = match parse_resume_hello(hello) {
        None => Err(ResumeDenial::Unknown),
        Some(_) if !host.enabled => Err(ResumeDenial::Disabled),
        Some((ResumeOp::Open, id)) => host
            .streams
            .open(id, owner)
            .map(|(pipe, io)| {
                let (connector, current) = watch::channel(gateway_connector(connect_gateway));
                let mut gateways = host.gateways.0.lock().unwrap_or_else(|p| p.into_inner());
                // An ended mux dropped its receiver.
                gateways.retain(|_, connector| !connector.is_closed());
                gateways.insert(id.to_owned(), connector);
                tokio::spawn(serve_stream_mux(io, move || {
                    let connect = current.borrow().clone();
                    connect()
                }));
                (ResumeOp::Open, pipe)
            })
            .map_err(ResumeDenial::from),
        Some((ResumeOp::Resume, id)) => host
            .streams
            .resume(id, &owner)
            .map(|pipe| {
                let gateways = host.gateways.0.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(connector) = gateways.get(id) {
                    connector.send_replace(gateway_connector(connect_gateway));
                }
                (ResumeOp::Resume, pipe)
            })
            .map_err(ResumeDenial::from),
    };
    let (op, pipe) = match opened {
        Ok(opened) => opened,
        Err(denial) => {
            tracing::info!(reason = denial as u8, "resumable relay mux refused");
            return secure
                .send_frame(&[RELAY_MUX_RESUME_NO, &[denial as u8][..]].concat())
                .await;
        }
    };
    secure.send_frame(RELAY_MUX_RESUME_OK).await?;
    let attached = SecureAttachment::attach(secure, &pipe).await;
    let exit = match attached {
        Ok(attachment) => {
            if op == ResumeOp::Resume {
                tracing::info!("resumable relay mux resumed on a new attach session");
            }
            attachment.run().await
        }
        Err(exit) => exit,
    };
    if !matches!(exit, AttachmentExit::Ended(_)) {
        tracing::info!(?exit, "resumable relay mux detached");
    }
    Ok(())
}

/// Serves the mux on a resumable stream until that stream ends. Attach sessions come and go
/// underneath, so no idle timeout applies: the stream's own limits end it (D15).
async fn serve_stream_mux<G, F, Fut>(io: ResumeIo, connect_gateway: F)
where
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<G>> + Send + 'static,
{
    let (stream_rx, stream_tx) = tokio::io::split(io);
    if let Err(error) = serve_frames(
        stream_rx,
        stream_tx,
        MuxCipher::Stream,
        connect_gateway,
        None,
    )
    .await
    {
        tracing::debug!(%error, "resumable relay mux ended");
    }
}

/// How mux frames travel, each behind a `u32 BE` length: as one Noise message of an attach session
/// (FXMUX1), or as they are on a resumable stream whose attachments are encrypted (FXMUX2).
#[derive(Clone)]
enum MuxCipher {
    Noise(Arc<Mutex<snow::TransportState>>),
    Stream,
}

impl MuxCipher {
    fn noise(transport: snow::TransportState) -> Self {
        Self::Noise(Arc::new(Mutex::new(transport)))
    }

    /// The longest frame the peer may send.
    fn max_wire(&self) -> usize {
        match self {
            Self::Noise(_) => MAX_ATTACH_FRAME + 16,
            Self::Stream => MAX_ATTACH_FRAME,
        }
    }

    /// Encrypts `plaintext` directly into `framed` as `[u32 BE len][wire bytes]`, reusing
    /// `framed`'s allocation across frames.
    fn seal_framed(&self, plaintext: &[u8], framed: &mut Vec<u8>) -> Result<(), AttachError> {
        match self {
            Self::Noise(transport) => {
                let max_wire = plaintext.len() + 16;
                if max_wire > MAX_ATTACH_FRAME {
                    return Err(AttachError::FrameTooLarge(max_wire));
                }
                framed.clear();
                framed.resize(4 + max_wire, 0);
                let written = {
                    let mut state = transport.lock().unwrap_or_else(|p| p.into_inner());
                    state
                        .write_message(plaintext, &mut framed[4..])
                        .map_err(|error| AttachError::DecryptFailed(error.to_string()))?
                };
                if written > MAX_ATTACH_FRAME {
                    return Err(AttachError::FrameTooLarge(written));
                }
                framed[..4].copy_from_slice(&(written as u32).to_be_bytes());
                framed.truncate(4 + written);
                Ok(())
            }
            Self::Stream => {
                if plaintext.len() > MAX_ATTACH_FRAME {
                    return Err(AttachError::FrameTooLarge(plaintext.len()));
                }
                framed.clear();
                framed.reserve(4 + plaintext.len());
                framed.extend_from_slice(&(plaintext.len() as u32).to_be_bytes());
                framed.extend_from_slice(plaintext);
                Ok(())
            }
        }
    }

    fn open(&self, wire: Vec<u8>) -> Result<Vec<u8>, AttachError> {
        match self {
            Self::Noise(transport) => {
                let mut plaintext = vec![0u8; wire.len().max(1)];
                let mut state = transport.lock().unwrap_or_else(|p| p.into_inner());
                let read = state
                    .read_message(&wire, &mut plaintext)
                    .map_err(|error| AttachError::DecryptFailed(error.to_string()))?;
                plaintext.truncate(read);
                Ok(plaintext)
            }
            Self::Stream => Ok(wire),
        }
    }
}

#[derive(Debug)]
pub enum MuxHandshakeError {
    /// Older daemon forwarded `FXMUX1` to HTTP/1.1 instead of acknowledging it; fall back to legacy.
    Unsupported,
    Transport(AttachError),
}

#[derive(Default)]
struct ChannelQueue {
    frames: VecDeque<Vec<u8>>,
    /// Sum of the lengths of `frames`.
    bytes: usize,
}

impl ChannelQueue {
    fn push(&mut self, frame: Vec<u8>) {
        self.bytes += frame.len();
        self.frames.push_back(frame);
    }
}

struct FairQueueState {
    control: VecDeque<Vec<u8>>,
    channels: HashMap<u32, ChannelQueue>,
    order: VecDeque<u32>,
    /// Client writers waiting for their channel to get back under its budget.
    blocked_writers: HashMap<u32, Waker>,
    dead: bool,
}

struct FairQueue {
    state: Mutex<FairQueueState>,
    notify: Notify,
    /// Woken whenever a channel frame leaves the queue or the queue dies.
    drained: Notify,
}

impl FairQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FairQueueState {
                control: VecDeque::new(),
                channels: HashMap::new(),
                order: VecDeque::new(),
                blocked_writers: HashMap::new(),
                dead: false,
            }),
            notify: Notify::new(),
            drained: Notify::new(),
        })
    }

    fn push_control(&self, frame: Vec<u8>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.dead {
            return false;
        }
        state.control.push_back(frame);
        drop(state);
        self.notify.notify_one();
        true
    }

    fn push_channel_frame(&self, channel: u32, frame: Vec<u8>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.dead {
            return false;
        }
        let existed = state.channels.contains_key(&channel);
        state.channels.entry(channel).or_default().push(frame);
        if !existed {
            state.order.push_back(channel);
        }
        drop(state);
        self.notify.notify_one();
        true
    }

    fn push_data(&self, channel: u32, payload: &[u8]) -> bool {
        if payload.is_empty() {
            return true;
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.dead {
            return false;
        }
        let existed = state.channels.contains_key(&channel);
        let queue = state.channels.entry(channel).or_default();
        for chunk in payload.chunks(RELAY_MUX_SEGMENT) {
            queue.push(encode_mux_frame(channel, MuxKind::Data, chunk));
        }
        if !existed {
            state.order.push_back(channel);
        }
        drop(state);
        self.notify.notify_one();
        true
    }

    fn mark_dead(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.dead = true;
        state.control.clear();
        state.channels.clear();
        state.order.clear();
        let writers = std::mem::take(&mut state.blocked_writers);
        drop(state);
        for (_, writer) in writers {
            writer.wake();
        }
        self.notify.notify_waiters();
        self.drained.notify_waiters();
    }

    /// Waits until `channel` holds less than [`CHANNEL_OUTBOUND_BUDGET`] queued bytes.
    /// Returns `false` once the queue is dead, so a reader whose writer died stops at once.
    async fn wait_for_budget(&self, channel: u32) -> bool {
        loop {
            // Registered before the check, so a drain between the check and the await wakes it.
            let mut drained = std::pin::pin!(self.drained.notified());
            drained.as_mut().enable();
            {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.dead {
                    return false;
                }
                let queued = state.channels.get(&channel).map_or(0, |queue| queue.bytes);
                if queued < CHANNEL_OUTBOUND_BUDGET {
                    return true;
                }
            }
            drained.await;
        }
    }

    /// [`Self::wait_for_budget`] for a poll-based writer: `Ready(false)` once the queue is dead.
    fn poll_budget(&self, channel: u32, cx: &mut Context<'_>) -> Poll<bool> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.dead {
            return Poll::Ready(false);
        }
        let queued = state.channels.get(&channel).map_or(0, |queue| queue.bytes);
        if queued < CHANNEL_OUTBOUND_BUDGET {
            return Poll::Ready(true);
        }
        state.blocked_writers.insert(channel, cx.waker().clone());
        Poll::Pending
    }

    /// Non-blocking pop used by `run_writer` to drain already-queued frames before flushing.
    fn try_pop_next(&self) -> Option<Vec<u8>> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(frame) = state.control.pop_front() {
            return Some(frame);
        }
        while let Some(channel) = state.order.pop_front() {
            let Some(queue) = state.channels.get_mut(&channel) else {
                continue;
            };
            let next = queue.frames.pop_front();
            if let Some(frame) = &next {
                queue.bytes -= frame.len();
            }
            let under_budget = queue.bytes < CHANNEL_OUTBOUND_BUDGET;
            if queue.frames.is_empty() {
                state.channels.remove(&channel);
            } else {
                state.order.push_back(channel);
            }
            if let Some(frame) = next {
                let writer = if under_budget {
                    state.blocked_writers.remove(&channel)
                } else {
                    None
                };
                drop(state);
                if let Some(writer) = writer {
                    writer.wake();
                }
                self.drained.notify_waiters();
                return Some(frame);
            }
        }
        None
    }

    async fn pop_next(&self) -> Option<Vec<u8>> {
        loop {
            // Register notification before checking so a concurrent push cannot be missed.
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            if let Some(frame) = self.try_pop_next() {
                return Some(frame);
            }
            {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.dead {
                    return None;
                }
            }
            notified.await;
        }
    }
}

/// Cap on frames and bytes written before forcing an explicit flush in `run_writer`.
/// Interactive single frames still flush immediately as soon as `FairQueue` drains.
const WRITER_MAX_UNFLUSHED_FRAMES: usize = 32;
const WRITER_MAX_UNFLUSHED_BYTES: usize = 256 * 1024;

async fn run_writer<W: AsyncWrite + Unpin>(
    mut writer: W,
    cipher: MuxCipher,
    queue: Arc<FairQueue>,
) {
    let mut framed = Vec::with_capacity(4 + RELAY_MUX_SEGMENT + 32);
    let mut unflushed_frames = 0usize;
    let mut unflushed_bytes = 0usize;
    loop {
        let next = if unflushed_frames > 0
            && unflushed_frames < WRITER_MAX_UNFLUSHED_FRAMES
            && unflushed_bytes < WRITER_MAX_UNFLUSHED_BYTES
        {
            match queue.try_pop_next() {
                Some(frame) => Some(frame),
                None => {
                    if writer.flush().await.is_err() {
                        queue.mark_dead();
                        return;
                    }
                    unflushed_frames = 0;
                    unflushed_bytes = 0;
                    queue.pop_next().await
                }
            }
        } else {
            if unflushed_frames > 0 {
                if writer.flush().await.is_err() {
                    queue.mark_dead();
                    return;
                }
                unflushed_frames = 0;
                unflushed_bytes = 0;
            }
            queue.pop_next().await
        };
        let Some(plaintext) = next else {
            if unflushed_frames > 0 {
                let _ = writer.flush().await;
            }
            return;
        };
        if plaintext.len() > MAX_ATTACH_FRAME {
            queue.mark_dead();
            return;
        }
        if cipher.seal_framed(&plaintext, &mut framed).is_err() {
            queue.mark_dead();
            return;
        }
        if writer.write_all(&framed).await.is_err() {
            queue.mark_dead();
            return;
        }
        unflushed_frames += 1;
        unflushed_bytes += framed.len();
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One open channel's input. On the host it feeds a gateway connection and `task` serves it; on
/// the client the channel's stream reads it.
struct InboundChannel {
    sender: mpsc::UnboundedSender<Vec<u8>>,
    load: Arc<InboundLoad>,
    /// While over budget: the `written` total last seen and when it was first seen.
    behind_since: Option<(u64, Instant)>,
    task: Option<tokio::task::AbortHandle>,
}

/// Bytes queued toward one channel's reader and the total it has taken so far.
#[derive(Default)]
struct InboundLoad {
    queued: AtomicUsize,
    written: AtomicU64,
    taken: Notify,
}

impl InboundLoad {
    /// The gateway took `len` bytes.
    fn took(&self, len: usize) {
        self.queued.fetch_sub(len, Ordering::AcqRel);
        self.written.fetch_add(len as u64, Ordering::AcqRel);
        self.taken.notify_waiters();
    }

    /// Waits until the gateway is back under `CHANNEL_INBOUND_BUDGET`, within the drain limits.
    async fn drain(&self) {
        let limit = tokio::time::Instant::now() + CHANNEL_DRAIN_LIMIT;
        loop {
            // Registered before the check, so a write between the check and the await wakes it.
            let mut taken = std::pin::pin!(self.taken.notified());
            taken.as_mut().enable();
            if self.queued.load(Ordering::Acquire) <= CHANNEL_INBOUND_BUDGET {
                return;
            }
            let until = limit.min(tokio::time::Instant::now() + CHANNEL_DRAIN_STALL);
            if tokio::time::timeout_at(until, taken).await.is_err() {
                return;
            }
        }
    }
}

impl InboundChannel {
    fn new(sender: mpsc::UnboundedSender<Vec<u8>>, load: Arc<InboundLoad>) -> Self {
        Self {
            sender,
            load,
            behind_since: None,
            task: None,
        }
    }

    fn is_full(&self, len: usize) -> bool {
        self.load.queued.load(Ordering::Acquire) + len > CHANNEL_INBOUND_MAX
    }

    /// Whether `len` more bytes may be queued at `now`; false means the gateway stopped
    /// reading and the channel must be reset.
    fn admit(&mut self, len: usize, now: Instant) -> bool {
        if self.is_full(len) {
            return false;
        }
        let queued = self.load.queued.load(Ordering::Acquire) + len;
        if queued <= CHANNEL_INBOUND_BUDGET {
            self.behind_since = None;
            return true;
        }
        let written = self.load.written.load(Ordering::Acquire);
        match self.behind_since {
            Some((seen, since)) if seen == written => {
                now.saturating_duration_since(since) < CHANNEL_INBOUND_STALL
            }
            // Newly behind, or the gateway took bytes since the last look: it is draining.
            _ => {
                self.behind_since = Some((written, now));
                true
            }
        }
    }
}

type InboundChannels = Arc<Mutex<HashMap<u32, InboundChannel>>>;

/// Ends a served mux on every exit, including when its future is dropped: channel inputs
/// close and the outbound queue refuses further frames.
struct MuxTeardown {
    queue: Arc<FairQueue>,
    channels: InboundChannels,
}

impl Drop for MuxTeardown {
    fn drop(&mut self) {
        self.channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.queue.mark_dead();
    }
}

pub async fn serve_mux<S, G, F, Fut>(
    secure: SecureStream<S>,
    connect_gateway: F,
    idle_timeout: Duration,
) -> Result<(), AttachError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<G>> + Send + 'static,
{
    let (stream_rx, stream_tx) = tokio::io::split(secure.inner);
    let cipher = MuxCipher::noise(secure.transport);
    serve_frames(
        stream_rx,
        stream_tx,
        cipher,
        connect_gateway,
        Some(idle_timeout),
    )
    .await
}

/// The mux itself, on any carrier of mux frames. `idle_timeout` ends a mux that hears nothing.
async fn serve_frames<R, W, G, F, Fut>(
    mut stream_rx: R,
    stream_tx: W,
    cipher: MuxCipher,
    connect_gateway: F,
    idle_timeout: Option<Duration>,
) -> Result<(), AttachError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    G: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<G>> + Send + 'static,
{
    let queue = FairQueue::new();
    let writer_task = tokio::spawn(run_writer(stream_tx, cipher.clone(), Arc::clone(&queue)));
    let _writer_abort = AbortOnDrop(writer_task.abort_handle());

    let channels: InboundChannels = Arc::new(Mutex::new(HashMap::new()));
    let connect_gateway = Arc::new(connect_gateway);
    let teardown = MuxTeardown {
        queue: Arc::clone(&queue),
        channels: Arc::clone(&channels),
    };
    // Channel tasks live only as long as the mux: dropping the set aborts each of them, and
    // with it the gateway connection (and any exec child) the channel was serving.
    let mut channel_tasks = tokio::task::JoinSet::new();

    let read_result = loop {
        let read = read_frame_or_end(&mut stream_rx, cipher.max_wire());
        let received = match idle_timeout {
            Some(limit) => match tokio::time::timeout(limit, read).await {
                Ok(received) => received,
                Err(_) => break Ok(()),
            },
            None => read.await,
        };
        let raw = match received {
            Ok(Some(frame)) => frame,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        let plaintext = match cipher.open(raw) {
            Ok(plaintext) => plaintext,
            Err(error) => break Err(error),
        };
        let Some((channel, kind, payload)) = decode_mux_frame(&plaintext) else {
            break Err(AttachError::DecryptFailed("malformed mux frame".into()));
        };
        match kind {
            MuxKind::Ping => {
                queue.push_control(encode_mux_frame(0, MuxKind::Pong, payload));
            }
            MuxKind::Pong => {}
            MuxKind::Open => {
                if channel == 0 {
                    continue;
                }
                while channel_tasks.try_join_next().is_some() {}
                let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let load = Arc::new(InboundLoad::default());
                let admitted = {
                    let mut map = channels.lock().unwrap_or_else(|p| p.into_inner());
                    if map.len() >= RELAY_MUX_MAX_CHANNELS || map.contains_key(&channel) {
                        false
                    } else {
                        map.insert(channel, InboundChannel::new(tx, Arc::clone(&load)));
                        true
                    }
                };
                if !admitted {
                    queue.push_channel_frame(
                        channel,
                        encode_mux_frame(channel, MuxKind::Close, &[]),
                    );
                    continue;
                }
                let connect = Arc::clone(&connect_gateway);
                let task_queue = Arc::clone(&queue);
                let task_channels = Arc::clone(&channels);
                let task = channel_tasks.spawn(async move {
                    let Ok(gateway) = connect().await else {
                        task_channels
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&channel);
                        task_queue.push_channel_frame(
                            channel,
                            encode_mux_frame(channel, MuxKind::Close, &[]),
                        );
                        return;
                    };
                    let (mut gw_rx, mut gw_tx) = tokio::io::split(gateway);
                    let to_gateway = AbortOnDrop(
                        tokio::spawn(async move {
                            while let Some(bytes) = rx.recv().await {
                                if gw_tx.write_all(&bytes).await.is_err() {
                                    break;
                                }
                                load.took(bytes.len());
                            }
                            let _ = gw_tx.shutdown().await;
                        })
                        .abort_handle(),
                    );
                    let mut buf = vec![0u8; RELAY_MUX_SEGMENT];
                    // The gateway is read only while this channel's queued output is under
                    // budget, so a slow relay pushes back on the gateway instead of the heap.
                    while task_queue.wait_for_budget(channel).await {
                        match gw_rx.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if !task_queue.push_data(channel, &buf[..n]) {
                                    break;
                                }
                            }
                        }
                    }
                    drop(to_gateway);
                    task_channels
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&channel);
                    task_queue.push_channel_frame(
                        channel,
                        encode_mux_frame(channel, MuxKind::Close, &[]),
                    );
                });
                if let Some(entry) = channels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_mut(&channel)
                {
                    entry.task = Some(task);
                }
            }
            MuxKind::Data => {
                let full = {
                    let map = channels.lock().unwrap_or_else(|p| p.into_inner());
                    map.get(&channel)
                        .filter(|entry| entry.is_full(payload.len()))
                        .map(|entry| (entry.sender.clone(), Arc::clone(&entry.load)))
                };
                if let Some((gateway, load)) = full {
                    // A gateway whose connection ended takes nothing more.
                    tokio::select! {
                        () = load.drain() => {}
                        () = gateway.closed() => {}
                    }
                }
                let mut map = channels.lock().unwrap_or_else(|p| p.into_inner());
                let Some(entry) = map.get_mut(&channel) else {
                    continue;
                };
                if entry.admit(payload.len(), Instant::now()) {
                    entry.load.queued.fetch_add(payload.len(), Ordering::AcqRel);
                    if entry.sender.send(payload.to_vec()).is_err() {
                        map.remove(&channel);
                    }
                    continue;
                }
                // The gateway stopped reading this channel. Waiting for it here would stall
                // Pong and every other channel, so only this channel is reset.
                if let Some(task) = map.remove(&channel).and_then(|entry| entry.task) {
                    task.abort();
                }
                drop(map);
                tracing::warn!(
                    channel,
                    "relay mux channel reset: its gateway stopped reading"
                );
                queue.push_channel_frame(channel, encode_mux_frame(channel, MuxKind::Close, &[]));
            }
            MuxKind::Close => {
                // Dropping the sender lets `to_gateway` flush and half-close `gw_tx` cleanly.
                channels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&channel);
            }
        }
    };

    drop(teardown);
    let _ = writer_task.await;
    read_result
}

struct ClientChannels {
    inbound: HashMap<u32, InboundChannel>,
    dead: bool,
    last_inbound: Instant,
    pong_seq: u64,
    /// When a channel was last opened or closed.
    last_channel_change: tokio::time::Instant,
    tasks: Vec<tokio::task::AbortHandle>,
}

pub struct RelayMuxClient {
    queue: Arc<FairQueue>,
    channels: Mutex<ClientChannels>,
    next_channel: AtomicU32,
    probe_now: Arc<Notify>,
    /// The sequence the next `Ping` carries; the host echoes it in its `Pong`.
    ping_sequence: AtomicU64,
    /// Every sequenced `Pong` with its arrival time.
    pongs: broadcast::Sender<(u64, tokio::time::Instant)>,
    resumable: Option<ResumableStream>,
}

/// What an FXMUX2 client has beyond FXMUX1: the stream it runs on and the route carrying it.
struct ResumableStream {
    pipe: ResumePipe,
    via: watch::Sender<DialedVia>,
    /// Asks whoever keeps the stream attached to move it to another session.
    replace: Arc<Notify>,
}

impl RelayMuxClient {
    pub async fn handshake<S>(
        mut secure: SecureStream<S>,
        ping_interval: Duration,
        silence_limit: Duration,
    ) -> Result<Arc<Self>, MuxHandshakeError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        secure
            .send_frame(RELAY_MUX_HELLO)
            .await
            .map_err(MuxHandshakeError::Transport)?;
        let reply = tokio::time::timeout(Duration::from_secs(10), secure.recv_frame())
            .await
            .map_err(|_| MuxHandshakeError::Transport(AttachError::StreamClosed))?;
        match reply {
            Ok(bytes) if bytes.as_slice() == RELAY_MUX_HELLO_OK => {}
            // An older daemon forwards `FXMUX1\r\n` to Axum, which answers HTTP 400 and closes.
            Ok(_) | Err(AttachError::StreamClosed) => return Err(MuxHandshakeError::Unsupported),
            Err(error) => return Err(MuxHandshakeError::Transport(error)),
        }

        let (stream_rx, stream_tx) = tokio::io::split(secure.inner);
        let cipher = MuxCipher::noise(secure.transport);
        let client = Self::start(stream_rx, stream_tx, cipher, None);
        if !ping_interval.is_zero() {
            let reprobe_grace = if silence_limit < RELAY_MUX_REPROBE_GRACE {
                (silence_limit / 2).max(Duration::from_millis(50))
            } else {
                RELAY_MUX_REPROBE_GRACE
            };
            tokio::spawn(client_ping_task(
                Arc::downgrade(&client),
                ping_interval,
                silence_limit,
                reprobe_grace,
                Arc::clone(&client.probe_now),
            ));
        }

        Ok(client)
    }

    /// An FXMUX2 client on a stream that already has its first attachment, dialed `via`. It runs
    /// no silence or reprobe rule: whoever keeps the stream attached decides about its path.
    pub fn over_stream(pipe: ResumePipe, io: ResumeIo, via: DialedVia) -> Arc<Self> {
        let (stream_rx, stream_tx) = tokio::io::split(io);
        let resumable = ResumableStream {
            pipe,
            via: watch::Sender::new(via),
            replace: Arc::new(Notify::new()),
        };
        Self::start(stream_rx, stream_tx, MuxCipher::Stream, Some(resumable))
    }

    /// The client and its reader and writer tasks on one carrier of mux frames.
    fn start<R, W>(
        stream_rx: R,
        stream_tx: W,
        cipher: MuxCipher,
        resumable: Option<ResumableStream>,
    ) -> Arc<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let queue = FairQueue::new();
        let client = Arc::new(Self {
            queue: Arc::clone(&queue),
            channels: Mutex::new(ClientChannels {
                inbound: HashMap::new(),
                dead: false,
                last_inbound: Instant::now(),
                pong_seq: 0,
                last_channel_change: tokio::time::Instant::now(),
                tasks: Vec::new(),
            }),
            next_channel: AtomicU32::new(1),
            probe_now: Arc::new(Notify::new()),
            ping_sequence: AtomicU64::new(0),
            pongs: broadcast::channel(PONG_BACKLOG).0,
            resumable,
        });

        let writer_handle =
            tokio::spawn(run_writer(stream_tx, cipher.clone(), Arc::clone(&queue))).abort_handle();
        let reader_handle = tokio::spawn(client_read_task(
            stream_rx,
            cipher,
            ReaderGuard(Arc::downgrade(&client)),
        ))
        .abort_handle();
        {
            let mut state = client.channels.lock().unwrap_or_else(|p| p.into_inner());
            if state.dead {
                writer_handle.abort();
                reader_handle.abort();
            } else {
                state.tasks.push(writer_handle);
                state.tasks.push(reader_handle);
            }
        }
        client
    }

    /// The state of the resumable stream; `None` for FXMUX1.
    pub fn resume_state(&self) -> Option<watch::Receiver<ResumeState>> {
        self.resumable.as_ref().map(|stream| stream.pipe.state())
    }

    /// Whether the resumable stream is between working attachments.
    pub fn is_detached(&self) -> bool {
        let Some(state) = self.resume_state() else {
            return false;
        };
        let current = *state.borrow();
        matches!(current, ResumeState::Interrupted { .. })
    }

    /// Returns once the resumable stream is attached again or gone for good, which marks the mux
    /// dead; at once for FXMUX1.
    pub async fn wait_attached(&self) {
        let Some(mut state) = self.resume_state() else {
            return;
        };
        // The pipe `self` holds keeps the sender alive, so the wait cannot fail.
        let ended = state
            .wait_for(|state| !matches!(state, ResumeState::Interrupted { .. }))
            .await
            .is_ok_and(|state| matches!(*state, ResumeState::Ended(_)));
        if ended {
            self.mark_dead();
        }
    }

    /// How the latest attachment was dialed; `None` for FXMUX1.
    pub fn attached_via(&self) -> Option<DialedVia> {
        self.resumable
            .as_ref()
            .map(|stream| stream.via.borrow().clone())
    }

    pub fn set_attached_via(&self, via: DialedVia) {
        if let Some(stream) = &self.resumable {
            stream.via.send_replace(via);
        }
    }

    /// Fires when the route under the stream was given up.
    pub fn replacement_requests(&self) -> Option<Arc<Notify>> {
        self.resumable
            .as_ref()
            .map(|stream| Arc::clone(&stream.replace))
    }

    /// Asks for the stream to move to another session; `false` for FXMUX1, which cannot.
    pub fn request_replacement(&self) -> bool {
        match &self.resumable {
            Some(stream) => {
                stream.replace.notify_one();
                true
            }
            None => false,
        }
    }

    pub fn open_channels(&self) -> usize {
        self.channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .inbound
            .len()
    }

    /// How long the mux has had no channel, or `None` while it has one.
    pub fn idle_for(&self) -> Option<Duration> {
        let state = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        state
            .inbound
            .is_empty()
            .then(|| state.last_channel_change.elapsed())
    }

    pub fn is_live(&self) -> bool {
        !self.channels.lock().unwrap_or_else(|p| p.into_inner()).dead
    }

    /// Triggers an immediate `Ping` probe; if no `Pong` arrives within the short reprobe
    /// grace, the mux is marked dead so callers redial on the new network interface promptly.
    pub fn probe_liveness_now(&self) {
        if self.is_live() {
            self.probe_now.notify_one();
        }
    }

    fn next_ping(&self) -> (u64, Vec<u8>) {
        let sequence = self.ping_sequence.fetch_add(1, Ordering::Relaxed);
        let frame = encode_mux_frame(0, MuxKind::Ping, &sequence.to_be_bytes());
        (sequence, frame)
    }

    /// Sends `samples` pings, [`RELAY_MUX_PROBE_SPACING`] apart without waiting for the previous
    /// answer, and returns the round trip of each one answered within `limit`. A host that does
    /// not echo the sequence yields no sample.
    pub async fn measure_rtt(&self, samples: usize, limit: Duration) -> Vec<Duration> {
        let mut pongs = self.pongs.subscribe();
        let mut spacing = tokio::time::interval(RELAY_MUX_PROBE_SPACING);
        spacing.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let deadline = tokio::time::sleep(limit);
        tokio::pin!(deadline);
        let mut unanswered: HashMap<u64, tokio::time::Instant> = HashMap::new();
        let mut sent = 0;
        let mut rtts = Vec::with_capacity(samples);
        while rtts.len() < samples {
            tokio::select! {
                () = &mut deadline => break,
                pong = pongs.recv() => match pong {
                    Ok((sequence, arrived)) => {
                        if let Some(sent_at) = unanswered.remove(&sequence) {
                            rtts.push(arrived.saturating_duration_since(sent_at));
                        }
                    }
                    // Lost answers count as unanswered pings.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = spacing.tick(), if sent < samples => {
                    let (sequence, frame) = self.next_ping();
                    unanswered.insert(sequence, tokio::time::Instant::now());
                    if !self.queue.push_control(frame) {
                        break;
                    }
                    sent += 1;
                }
            }
        }
        rtts
    }

    pub fn mark_dead(&self) {
        // A dead mux discards what its stream still holds: none of it may arrive later.
        if let Some(stream) = &self.resumable {
            stream.pipe.abort();
        }
        let tasks = {
            let mut state = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            state.dead = true;
            state.inbound.clear();
            std::mem::take(&mut state.tasks)
        };
        for handle in tasks {
            handle.abort();
        }
        self.queue.mark_dead();
    }
}

impl Drop for RelayMuxClient {
    fn drop(&mut self) {
        let tasks = {
            let mut state = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut state.tasks)
        };
        for handle in tasks {
            handle.abort();
        }
        self.queue.mark_dead();
    }
}

impl RelayMuxClient {
    pub fn open_stream(self: &Arc<Self>) -> io::Result<RelayMuxStream> {
        let mut channel = self.next_channel.fetch_add(1, Ordering::Relaxed);
        if channel == 0 {
            channel = self.next_channel.fetch_add(1, Ordering::Relaxed);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let load = Arc::new(InboundLoad::default());
        {
            let mut state = self.channels.lock().unwrap_or_else(|p| p.into_inner());
            if state.dead {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "relay mux transport closed",
                ));
            }
            if state.inbound.len() >= RELAY_MUX_MAX_CHANNELS {
                return Err(io::Error::other("relay mux channel limit reached"));
            }
            state
                .inbound
                .insert(channel, InboundChannel::new(tx, Arc::clone(&load)));
            state.last_channel_change = tokio::time::Instant::now();
        }
        if !self
            .queue
            .push_channel_frame(channel, encode_mux_frame(channel, MuxKind::Open, &[]))
        {
            self.channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .inbound
                .remove(&channel);
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "relay mux transport closed",
            ));
        }
        Ok(RelayMuxStream {
            mux: Arc::clone(self),
            channel,
            inbound: rx,
            load,
            pending: Vec::new(),
            pending_at: 0,
            eof: false,
            write_closed: AtomicBool::new(false),
        })
    }

    fn close_write(&self, channel: u32) {
        self.queue
            .push_channel_frame(channel, encode_mux_frame(channel, MuxKind::Close, &[]));
    }

    fn detach_channel(&self, channel: u32) {
        let mut state = self.channels.lock().unwrap_or_else(|p| p.into_inner());
        state.inbound.remove(&channel);
        state.last_channel_change = tokio::time::Instant::now();
    }
}

/// Held by the reader task, so the mux is dead once its reader is gone for any reason, including
/// the shutdown of the runtime that ran it. A mux left live then would be reused, and its
/// streams would never receive a byte.
struct ReaderGuard(std::sync::Weak<RelayMuxClient>);

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if let Some(mux) = self.0.upgrade() {
            mux.mark_dead();
        }
    }
}

async fn client_read_task<R: AsyncRead + Unpin>(
    mut reader: R,
    cipher: MuxCipher,
    guard: ReaderGuard,
) {
    loop {
        let raw = match read_frame_or_end(&mut reader, cipher.max_wire()).await {
            Ok(Some(frame)) => frame,
            Ok(None) | Err(_) => break,
        };
        let Some(mux) = guard.0.upgrade() else {
            return;
        };
        let Ok(plaintext) = cipher.open(raw) else {
            break;
        };
        let Some((channel, kind, payload)) = decode_mux_frame(&plaintext) else {
            break;
        };
        if matches!(kind, MuxKind::Data) {
            // As on the host: a reader far behind slows the tunnel for a bounded time.
            let full = {
                let state = mux.channels.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .inbound
                    .get(&channel)
                    .filter(|entry| entry.is_full(payload.len()))
                    .map(|entry| (entry.sender.clone(), Arc::clone(&entry.load)))
            };
            if let Some((reader, load)) = full {
                tokio::select! {
                    () = load.drain() => {}
                    () = reader.closed() => {}
                }
            }
        }
        {
            let mut state = mux.channels.lock().unwrap_or_else(|p| p.into_inner());
            state.last_inbound = Instant::now();
            match kind {
                MuxKind::Data => {
                    let Some(entry) = state.inbound.get_mut(&channel) else {
                        continue;
                    };
                    if entry.admit(payload.len(), Instant::now()) {
                        entry.load.queued.fetch_add(payload.len(), Ordering::AcqRel);
                        // Fails only when the stream was dropped, which detaches the channel.
                        let _ = entry.sender.send(payload.to_vec());
                        continue;
                    }
                    state.inbound.remove(&channel);
                    state.last_channel_change = tokio::time::Instant::now();
                    drop(state);
                    tracing::warn!(
                        channel,
                        "relay mux channel reset: its reader stopped reading"
                    );
                    mux.close_write(channel);
                }
                MuxKind::Close => {
                    state.inbound.remove(&channel);
                    state.last_channel_change = tokio::time::Instant::now();
                }
                MuxKind::Ping => {
                    drop(state);
                    mux.queue
                        .push_control(encode_mux_frame(0, MuxKind::Pong, payload));
                }
                MuxKind::Pong => {
                    state.pong_seq = state.pong_seq.wrapping_add(1);
                    // An empty or foreign payload answers no measurement. Sending fails only
                    // when nothing is measuring.
                    if let Ok(sequence) = <[u8; 8]>::try_from(payload) {
                        let _ = mux
                            .pongs
                            .send((u64::from_be_bytes(sequence), tokio::time::Instant::now()));
                    }
                }
                MuxKind::Open => {}
            }
        }
    }
}

async fn client_ping_task(
    mux: std::sync::Weak<RelayMuxClient>,
    ping_interval: Duration,
    silence_limit: Duration,
    reprobe_grace: Duration,
    probe_now: Arc<Notify>,
) {
    struct ReprobeWindow {
        baseline_pong_seq: u64,
        deadline: tokio::time::Instant,
    }
    let mut ticker = tokio::time::interval(ping_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    let mut reprobe: Option<ReprobeWindow> = None;
    loop {
        let woke_by_probe = tokio::select! {
            _ = ticker.tick() => false,
            _ = probe_now.notified() => true,
            _ = async {
                tokio::time::sleep_until(reprobe.as_ref().expect("guarded").deadline).await
            }, if reprobe.is_some() => false,
        };
        let Some(mux) = mux.upgrade() else {
            return;
        };
        let expired = {
            let state = mux.channels.lock().unwrap_or_else(|p| p.into_inner());
            if state.dead {
                return;
            }
            if let Some(window) = &reprobe {
                if state.pong_seq != window.baseline_pong_seq {
                    reprobe = None;
                }
            }
            if woke_by_probe && reprobe.is_none() {
                reprobe = Some(ReprobeWindow {
                    baseline_pong_seq: state.pong_seq,
                    deadline: tokio::time::Instant::now() + reprobe_grace,
                });
            }
            let reprobe_expired = reprobe
                .as_ref()
                .is_some_and(|window| tokio::time::Instant::now() >= window.deadline);
            reprobe_expired || state.last_inbound.elapsed() >= silence_limit
        };
        if expired {
            mux.mark_dead();
            return;
        }
        let (_, ping) = mux.next_ping();
        if !mux.queue.push_control(ping) {
            mux.mark_dead();
            return;
        }
    }
}

pub struct RelayMuxStream {
    mux: Arc<RelayMuxClient>,
    channel: u32,
    inbound: mpsc::UnboundedReceiver<Vec<u8>>,
    load: Arc<InboundLoad>,
    pending: Vec<u8>,
    pending_at: usize,
    eof: bool,
    write_closed: AtomicBool,
}

impl RelayMuxStream {
    /// Triggers an immediate channel-0 Ping probe on the underlying mux so a half-open
    /// transport is marked dead within `RELAY_MUX_REPROBE_GRACE` instead of waiting out
    /// `RELAY_MUX_SILENCE_LIMIT`.
    pub fn probe_liveness_now(&self) {
        self.mux.probe_liveness_now();
    }
}

impl Drop for RelayMuxStream {
    fn drop(&mut self) {
        if !self.write_closed.swap(true, Ordering::AcqRel) {
            self.mux.close_write(self.channel);
        }
        self.mux.detach_channel(self.channel);
    }
}

impl RelayMuxStream {
    /// The state of the resumable stream under this channel; `None` for FXMUX1.
    pub fn resume_state(&self) -> Option<watch::Receiver<ResumeState>> {
        self.mux.resume_state()
    }

    /// The route carrying this channel, which changes when the resumable stream moves to
    /// another session; `None` for FXMUX1.
    pub fn attached_via(&self) -> Option<watch::Receiver<DialedVia>> {
        let resumable = self.mux.resumable.as_ref();
        resumable.map(|stream| stream.via.subscribe())
    }
}

impl AsyncRead for RelayMuxStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.pending_at < self.pending.len() {
                let available = &self.pending[self.pending_at..];
                let n = available.len().min(buf.remaining());
                buf.put_slice(&available[..n]);
                self.pending_at += n;
                return Poll::Ready(Ok(()));
            }
            if self.eof {
                return Poll::Ready(Ok(()));
            }
            match self.inbound.poll_recv(cx) {
                Poll::Ready(Some(bytes)) => {
                    self.load.took(bytes.len());
                    self.pending = bytes;
                    self.pending_at = 0;
                }
                Poll::Ready(None) => {
                    self.eof = true;
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for RelayMuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.write_closed.load(Ordering::Acquire) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "relay mux channel closed",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // An upload faster than the relay waits here instead of piling up in memory.
        let accepted = &buf[..buf.len().min(CHANNEL_OUTBOUND_BUDGET)];
        let open = match self.mux.queue.poll_budget(self.channel, cx) {
            Poll::Ready(open) => open && self.mux.queue.push_data(self.channel, accepted),
            Poll::Pending => return Poll::Pending,
        };
        if !open {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "relay mux transport closed",
            )));
        }
        Poll::Ready(Ok(accepted.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.write_closed.swap(true, Ordering::AcqRel) {
            self.mux.close_write(self.channel);
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[path = "relay_mux_tests.rs"]
mod tests;
