//! Loopback-only HTTP Range media stream proxy for the mobile companion (`com.ferryx.mobile`).
//!
//! When the phone reaches a paired computer over an end-to-end encrypted Noise IK channel (direct
//! or relay), `<video>`, `<audio>`, and `<iframe>` elements cannot attach custom headers or decrypt
//! Noise frames directly. [`start_stream`] eagerly opens ONE authenticated Noise IK channel,
//! upgrades it with `FXMUX1` multiplexing, binds `127.0.0.1:0`, and serves one capability URL
//! `http://127.0.0.1:<port>/<token>`. Every `GET`/`HEAD` (including concurrent `Range: bytes=...`
//! probes and seeks) opens a lightweight mux stream over that single encrypted tunnel so single-use
//! relay sessions never fail on subsequent Range requests and zero whole-file buffering is needed.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ferryx_attach_core::crypto::{read_frame_or_end, write_frame, MAX_ATTACH_FRAME};
use ferryx_attach_core::SecureStream;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};
use tokio::task::{JoinHandle, JoinSet};

use crate::attach_bridge::{self, BridgeError, CommandError, StreamParams};
use crate::preview_proxy::CutReported;

/// Why a stream could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MediaError {
    #[error("Invalid remote media stream token.")]
    InvalidToken,
    #[error("Could not open a local media stream port.")]
    BindFailed,
    #[error("{0}")]
    Upstream(BridgeError),
}

impl MediaError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidToken => "INVALID_REQUEST",
            Self::BindFailed => "MEDIA_PROXY_BIND_FAILED",
            Self::Upstream(error) => error.code(),
        }
    }
}

impl From<BridgeError> for MediaError {
    fn from(error: BridgeError) -> Self {
        Self::Upstream(error)
    }
}

impl From<MediaError> for CommandError {
    fn from(error: MediaError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

const IDLE_TTL_MS: u64 = 15 * 60 * 1000;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ACTIVE_MEDIA_STREAMS: usize = 8;
const MAX_CONNS_PER_STREAM: usize = 24;
const MUX_HELLO: &[u8] = b"FXMUX1\r\n";
const MUX_HELLO_OK: &[u8] = b"FXMUX1OK\r\n";
const MUX_SEGMENT: usize = 32 * 1024;
const MUX_PING_INTERVAL: Duration = Duration::from_secs(15);

const MUX_KIND_OPEN: u8 = 1;
const MUX_KIND_DATA: u8 = 2;
const MUX_KIND_CLOSE: u8 = 3;
const MUX_KIND_PING: u8 = 4;
const MUX_KIND_PONG: u8 = 5;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type ProxyBody = BoxBody<Bytes, BoxError>;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn digest(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

fn same_digest(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn is_stream_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn is_safe_media_content_type(raw: &str) -> bool {
    let essence = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "video/mp4"
            | "video/quicktime"
            | "video/webm"
            | "video/ogg"
            | "audio/mpeg"
            | "audio/mp4"
            | "audio/wav"
            | "audio/flac"
            | "audio/aac"
            | "audio/ogg"
            | "audio/opus"
            | "audio/webm"
            | "application/pdf"
    )
}

fn encode_mux_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.extend_from_slice(&channel.to_be_bytes());
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

fn decode_mux_frame(bytes: &[u8]) -> Option<(u32, u8, &[u8])> {
    if bytes.len() < 5 {
        return None;
    }
    let channel = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let kind = bytes[4];
    Some((channel, kind, &bytes[5..]))
}

fn empty_body() -> ProxyBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

fn status_only(status: StatusCode) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(empty_body())
        .unwrap_or_else(|_| Response::new(empty_body()))
}

/// Minimal `FXMUX1` client over a completed Noise IK `SecureStream`.
///
/// Supports unlimited sequential and concurrent HTTP/1.1 Range streams over a single direct or
/// single-use relay Noise session, with 15-second keepalive pings so paused videos never time out.
struct MediaMuxClient {
    out_tx: mpsc::Sender<Vec<u8>>,
    channels: Arc<Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>>,
    next_channel: AtomicU32,
    dead: Arc<AtomicBool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl MediaMuxClient {
    async fn connect<S>(mut secure: SecureStream<S>) -> Result<Arc<Self>, BridgeError>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        tokio::time::timeout(UPSTREAM_TIMEOUT, async {
            secure
                .send_frame(MUX_HELLO)
                .await
                .map_err(|_| BridgeError::Unreachable)?;
            let reply = secure
                .recv_frame()
                .await
                .map_err(|_| BridgeError::Unreachable)?;
            if reply.as_slice() != MUX_HELLO_OK {
                return Err(BridgeError::HandshakeFailed);
            }
            Ok(())
        })
        .await
        .map_err(|_| BridgeError::Timeout)??;

        let SecureStream { inner, transport } = secure;
        let transport = Arc::new(Mutex::new(transport));
        let (mut net_rx, mut net_tx) = tokio::io::split(inner);
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
        let channels: Arc<Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let dead = Arc::new(AtomicBool::new(false));

        // Writer task: encrypts and transmits queued mux frames over Noise IK.
        let write_transport = Arc::clone(&transport);
        let write_dead = Arc::clone(&dead);
        let write_channels = Arc::clone(&channels);
        let writer_task = tokio::spawn(async move {
            while let Some(plain) = out_rx.recv().await {
                if plain.len() > MAX_ATTACH_FRAME {
                    break;
                }
                let mut cipher = vec![0u8; plain.len() + 16];
                let written = write_transport
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .write_message(&plain, &mut cipher);
                let Ok(written) = written else { break };
                if write_frame(&mut net_tx, &cipher[..written]).await.is_err() {
                    break;
                }
            }
            write_dead.store(true, Ordering::SeqCst);
            write_channels
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            let _ = net_tx.shutdown().await;
        });

        // Reader task: decrypts inbound Noise frames and demuxes per-channel Data/Close.
        let read_transport = Arc::clone(&transport);
        let read_dead = Arc::clone(&dead);
        let read_channels = Arc::clone(&channels);
        let pong_tx = out_tx.clone();
        let reader_task = tokio::spawn(async move {
            while let Ok(Some(frame)) = read_frame_or_end(&mut net_rx, MAX_ATTACH_FRAME + 16).await
            {
                let mut plain = vec![0u8; frame.len().max(1)];
                let read = read_transport
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .read_message(&frame, &mut plain);
                let Ok(read) = read else { break };
                let Some((channel, kind, payload)) = decode_mux_frame(&plain[..read]) else {
                    break;
                };
                match kind {
                    MUX_KIND_PING => {
                        let _ = pong_tx.try_send(encode_mux_frame(0, MUX_KIND_PONG, payload));
                    }
                    MUX_KIND_PONG => {}
                    MUX_KIND_DATA => {
                        let tx = read_channels
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get(&channel)
                            .cloned();
                        if let Some(tx) = tx {
                            if tx.send(payload.to_vec()).await.is_err() {
                                read_channels
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .remove(&channel);
                            }
                        }
                    }
                    MUX_KIND_CLOSE => {
                        read_channels
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&channel);
                    }
                    _ => {}
                }
            }
            read_dead.store(true, Ordering::SeqCst);
            read_channels
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        });

        // Keepalive ping task: keeps host `RELAY_MUX_IDLE_TIMEOUT` (120s) alive during pauses.
        let ping_tx = out_tx.clone();
        let ping_dead = Arc::clone(&dead);
        let ping_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(MUX_PING_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if ping_dead.load(Ordering::SeqCst) {
                    break;
                }
                if ping_tx
                    .send(encode_mux_frame(0, MUX_KIND_PING, &[]))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        Ok(Arc::new(Self {
            out_tx,
            channels,
            next_channel: AtomicU32::new(1),
            dead,
            tasks: Mutex::new(vec![writer_task, reader_task, ping_task]),
        }))
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    async fn open_stream(&self) -> Result<DuplexStream, BridgeError> {
        if self.is_dead() {
            return Err(BridgeError::Unreachable);
        }
        let channel = self.next_channel.fetch_add(1, Ordering::Relaxed);
        if channel == 0 {
            return Err(BridgeError::Unreachable);
        }
        let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(32);
        self.channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(channel, in_tx);

        if self
            .out_tx
            .send(encode_mux_frame(channel, MUX_KIND_OPEN, &[]))
            .await
            .is_err()
        {
            self.channels
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&channel);
            return Err(BridgeError::Unreachable);
        }

        let (local, remote) = tokio::io::duplex(4 * MUX_SEGMENT);
        let (mut app_rx, mut app_tx) = tokio::io::split(remote);

        let out_tx = self.out_tx.clone();
        let channels = Arc::clone(&self.channels);
        tokio::spawn(async move {
            let mut buf = vec![0u8; MUX_SEGMENT];
            loop {
                match app_rx.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if out_tx
                            .send(encode_mux_frame(channel, MUX_KIND_DATA, &buf[..n]))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            let _ = out_tx
                .send(encode_mux_frame(channel, MUX_KIND_CLOSE, &[]))
                .await;
            channels
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&channel);
        });

        let channels_rx = Arc::clone(&self.channels);
        tokio::spawn(async move {
            while let Some(chunk) = in_rx.recv().await {
                if app_tx.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = app_tx.shutdown().await;
            channels_rx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&channel);
        });

        Ok(local)
    }

    fn close(&self) {
        self.dead.store(true, Ordering::SeqCst);
        self.channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        for task in self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
    }
}

impl Drop for MediaMuxClient {
    fn drop(&mut self) {
        self.close();
    }
}

struct MediaStreamEntry {
    stream_id: String,
    port: u16,
    local_token_hash: [u8; 32],
    remote_stream_token: String,
    mux: Arc<MediaMuxClient>,
    stopped: AtomicBool,
    active_conns: AtomicUsize,
    last_active_ms: AtomicU64,
    shutdown: Notify,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl MediaStreamEntry {
    fn touch(&self) {
        self.last_active_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.shutdown.notify_waiters();
        self.mux.close();
        if let Some(handle) = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }
}

struct ActiveConnGuard(Arc<MediaStreamEntry>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

static REGISTRY: LazyLock<Mutex<HashMap<String, Arc<MediaStreamEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

async fn handle_media_request(
    entry: Arc<MediaStreamEntry>,
    req: Request<Incoming>,
) -> Result<Response<ProxyBody>, Infallible> {
    if entry.stopped.load(Ordering::SeqCst) || entry.mux.is_dead() {
        return Ok(status_only(StatusCode::SERVICE_UNAVAILABLE));
    }

    // 1. Exact single Host header check (DNS rebinding protection; rejects duplicate Host headers).
    let expected_host = format!("127.0.0.1:{}", entry.port);
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let host_ok = match (hosts.next(), hosts.next()) {
        (Some(first), None) => first.to_str().ok() == Some(expected_host.as_str()),
        _ => false,
    };
    if !host_ok {
        return Ok(status_only(StatusCode::FORBIDDEN));
    }

    // 2. Method allowlist: GET and HEAD only.
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return Ok(status_only(StatusCode::METHOD_NOT_ALLOWED));
    }

    // 3. Constant-time capability path token check (exact single leading '/').
    let Some(path_token) = req.uri().path().strip_prefix('/') else {
        return Ok(status_only(StatusCode::NOT_FOUND));
    };
    if path_token.contains('/')
        || !same_digest(&digest(path_token.as_bytes()), &entry.local_token_hash)
    {
        return Ok(status_only(StatusCode::NOT_FOUND));
    }

    entry.touch();

    // 4. Open a fresh mux stream on the single E2E Noise IK tunnel and forward the Range request.
    let pipe = match entry.mux.open_stream().await {
        Ok(pipe) => pipe,
        Err(_) => return Ok(status_only(StatusCode::BAD_GATEWAY)),
    };
    let (mut sender, conn) = match tokio::time::timeout(
        UPSTREAM_TIMEOUT,
        hyper::client::conn::http1::handshake(TokioIo::new(CutReported::new(
            pipe,
            Arc::clone(&entry.mux.dead),
        ))),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => return Ok(status_only(StatusCode::BAD_GATEWAY)),
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let upstream_path = format!(
        "/api/v1/workspace/worktree-file-stream/{}",
        entry.remote_stream_token
    );
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(&upstream_path)
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close");
    if let Some(range) = req.headers().get(header::RANGE) {
        builder = builder.header(header::RANGE, range.clone());
    }
    let Ok(upstream_req) = builder.body(Empty::<Bytes>::new()) else {
        return Ok(status_only(StatusCode::BAD_REQUEST));
    };

    let upstream_resp =
        match tokio::time::timeout(UPSTREAM_TIMEOUT, sender.send_request(upstream_req)).await {
            Ok(Ok(resp)) => resp,
            _ => return Ok(status_only(StatusCode::BAD_GATEWAY)),
        };

    let status = upstream_resp.status();
    let mut out = Response::builder().status(status);
    if let Some(ct) = upstream_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        if is_safe_media_content_type(ct) {
            if let Ok(val) = HeaderValue::from_str(ct) {
                out = out.header(header::CONTENT_TYPE, val);
            }
        } else {
            out = out
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                )
                .header(
                    header::CONTENT_DISPOSITION,
                    HeaderValue::from_static("attachment"),
                );
        }
    }
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(val) = upstream_resp.headers().get(&name) {
            out = out.header(name, val.clone());
        }
    }
    out = out
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .header(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        )
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );

    let body: ProxyBody = if method == Method::HEAD {
        empty_body()
    } else {
        let touch_entry = Arc::clone(&entry);
        let mapped = upstream_resp.into_body().map_frame(move |frame| {
            touch_entry.touch();
            frame
        });
        mapped.map_err(|err| Box::new(err) as BoxError).boxed()
    };

    let response = out.body(body).unwrap_or_else(|_| {
        Response::new(
            Full::new(Bytes::new())
                .map_err(|never| match never {})
                .boxed(),
        )
    });
    Ok(response)
}

async fn start_entry_with_mux(
    stream_id: String,
    remote_stream_token: String,
    mux: Arc<MediaMuxClient>,
) -> Result<(Arc<MediaStreamEntry>, String), MediaError> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|_| MediaError::BindFailed)?;
    let port = listener
        .local_addr()
        .map_err(|_| MediaError::BindFailed)?
        .port();

    let local_token = random_token();
    let entry = Arc::new(MediaStreamEntry {
        stream_id: stream_id.clone(),
        port,
        local_token_hash: digest(local_token.as_bytes()),
        remote_stream_token,
        mux,
        stopped: AtomicBool::new(false),
        active_conns: AtomicUsize::new(0),
        last_active_ms: AtomicU64::new(now_ms()),
        shutdown: Notify::new(),
        task: Mutex::new(None),
    });

    let serve_entry = Arc::clone(&entry);
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        let mut idle_tick = tokio::time::interval(Duration::from_secs(30));
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = serve_entry.shutdown.notified() => break,
                _ = idle_tick.tick() => {
                    if serve_entry.mux.is_dead() {
                        break;
                    }
                    let idle = serve_entry.active_conns.load(Ordering::Acquire) == 0
                        && now_ms().saturating_sub(serve_entry.last_active_ms.load(Ordering::Relaxed)) >= IDLE_TTL_MS;
                    if idle {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((mut tcp, _)) = accepted else { continue };
                    if serve_entry.active_conns.load(Ordering::Acquire) >= MAX_CONNS_PER_STREAM {
                        connections.spawn(async move {
                            let _ = tcp.write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            ).await;
                            let _ = tcp.shutdown().await;
                        });
                        continue;
                    }
                    serve_entry.active_conns.fetch_add(1, Ordering::AcqRel);
                    serve_entry.touch();
                    let conn_entry = Arc::clone(&serve_entry);
                    connections.spawn(async move {
                        let _guard = ActiveConnGuard(Arc::clone(&conn_entry));
                        let _ = tcp.set_nodelay(true);
                        let service = service_fn(move |req| {
                            handle_media_request(Arc::clone(&conn_entry), req)
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(tcp), service)
                            .await;
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        drop(listener);
        serve_entry.stopped.store(true, Ordering::SeqCst);
        serve_entry.mux.close();
        connections.shutdown().await;
        REGISTRY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&serve_entry.stream_id);
    });
    *entry.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);

    Ok((entry, local_token))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaStreamStartRequest {
    #[serde(flatten)]
    pub params: StreamParams,
    pub stream_token: String,
}

#[derive(Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct MediaStreamStarted {
    pub stream_id: String,
    pub port: u16,
    pub url: String,
}

/// `url` carries the local token.
impl std::fmt::Debug for MediaStreamStarted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MediaStreamStarted")
            .field("stream_id", &self.stream_id)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// Starts a loopback HTTP Range proxy for one E2E-encrypted remote media stream. The keys and
/// pins are in `dir`.
pub async fn start_stream(
    dir: &Path,
    request: MediaStreamStartRequest,
) -> Result<MediaStreamStarted, MediaError> {
    if !is_stream_token(&request.stream_token) {
        return Err(MediaError::InvalidToken);
    }
    attach_bridge::tunnel_target(&request.params)?;
    let identity = attach_bridge::device_identity(dir).await?;
    // Eagerly establish ONE Noise IK + FXMUX1 tunnel so single-use relay sessions serve unlimited
    // sequential and concurrent Range requests without re-dialing or expiring after 30s.
    let secure =
        attach_bridge::open_pinned_stream(dir, &identity, &request.params, UPSTREAM_TIMEOUT)
            .await?;
    let mux = MediaMuxClient::connect(secure).await?;

    let stream_id = uuid::Uuid::new_v4().to_string();
    let (entry, local_token) =
        start_entry_with_mux(stream_id.clone(), request.stream_token, mux).await?;
    let port = entry.port;

    {
        let mut map = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= MAX_ACTIVE_MEDIA_STREAMS {
            if let Some(oldest_id) = map
                .iter()
                .min_by_key(|(_, e)| e.last_active_ms.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            {
                if let Some(old) = map.remove(&oldest_id) {
                    old.stop();
                }
            }
        }
        map.insert(stream_id.clone(), entry);
    }

    Ok(MediaStreamStarted {
        stream_id,
        port,
        url: format!("http://127.0.0.1:{port}/{local_token}"),
    })
}

/// Stops an active loopback media stream proxy and tears down all active connections.
pub fn stop_stream(stream_id: &str) {
    if let Some(entry) = REGISTRY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(stream_id)
    {
        entry.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_attach_core::{
        crypto::decode_key, generate_attach_identity, AttachInitiator, AttachResponder,
    };
    use tokio::io::AsyncBufReadExt;

    #[test]
    fn content_type_allowlist_blocks_svg_and_html() {
        assert!(is_safe_media_content_type("video/mp4"));
        assert!(is_safe_media_content_type(
            "application/pdf; charset=binary"
        ));
        assert!(is_safe_media_content_type("audio/mpeg"));
        assert!(!is_safe_media_content_type("image/svg+xml"));
        assert!(!is_safe_media_content_type("text/html"));
    }

    /// Serves one request whose answer states no length, then finishes it or drops the tunnel.
    async fn lengthless_answer(finished: bool) -> String {
        let phone = generate_attach_identity();
        let machine = generate_attach_identity();
        let (phone_io, machine_io) = tokio::io::duplex(256 * 1024);
        let responder = AttachResponder::new(&machine, "mach-1", "sess-once", "epoch-1").unwrap();
        let server = tokio::spawn(async move {
            let (mut secure, _) = responder.accept(machine_io, |_| true).await.unwrap();
            assert_eq!(secure.recv_frame().await.unwrap().as_slice(), MUX_HELLO);
            secure.send_frame(MUX_HELLO_OK).await.unwrap();
            let channel = loop {
                let plain = secure.recv_frame().await.unwrap();
                let (channel, kind, _) = decode_mux_frame(&plain).unwrap();
                if kind == MUX_KIND_DATA {
                    break channel;
                }
            };
            let answer =
                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\npart one";
            secure
                .send_frame(&encode_mux_frame(channel, MUX_KIND_DATA, answer))
                .await
                .unwrap();
            if finished {
                secure
                    .send_frame(&encode_mux_frame(channel, MUX_KIND_CLOSE, &[]))
                    .await
                    .unwrap();
                while secure.recv_frame().await.is_ok() {}
            }
        });
        let initiator = AttachInitiator::new(
            &decode_key(&phone.private_key).unwrap(),
            &machine.public_key,
            "mach-1",
            "sess-once",
            "epoch-1",
        )
        .unwrap();
        let (secure, _) = initiator.connect(phone_io).await.unwrap();
        let mux = MediaMuxClient::connect(secure).await.unwrap();
        let (entry, token) = start_entry_with_mux(format!("s-{finished}"), "tok".into(), mux)
            .await
            .unwrap();
        let answer = raw(entry.port, &token).await;
        entry.stop();
        server.abort();
        answer
    }

    async fn raw(port: u16, path: &str) -> String {
        let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request =
            format!("GET /{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        tcp.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        tcp.read_to_end(&mut answer).await.unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_complete_only_when_the_machine_finished_it() {
        const LAST_CHUNK: &str = "\r\n0\r\n\r\n";
        let finished = lengthless_answer(true).await;
        assert!(finished.contains("part one"), "{finished}");
        assert!(finished.ends_with(LAST_CHUNK), "{finished}");
        let cut = lengthless_answer(false).await;
        assert!(cut.contains("part one"), "{cut}");
        assert!(!cut.ends_with(LAST_CHUNK), "{cut}");
    }

    #[tokio::test]
    async fn single_fxmux1_tunnel_serves_multiple_range_seeks_and_enforces_host_and_stop() {
        let client_id = generate_attach_identity();
        let machine_id = generate_attach_identity();
        let client_pub = decode_key(&client_id.public_key).unwrap();
        let client_priv = decode_key(&client_id.private_key).unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let file_bytes: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let server_bytes = file_bytes.clone();

        // Mock remote host speaking Noise IK + FXMUX1 over the single duplex link.
        let server_machine_id = machine_id.clone();
        let server = tokio::spawn(async move {
            let responder =
                AttachResponder::new(&server_machine_id, "mach-1", "sess-once", "epoch-1").unwrap();
            let (mut secure, _) = responder
                .accept(server_io, move |key| key == &client_pub)
                .await
                .unwrap();
            let hello = secure.recv_frame().await.unwrap();
            assert_eq!(hello.as_slice(), MUX_HELLO);
            secure.send_frame(MUX_HELLO_OK).await.unwrap();

            let SecureStream { inner, transport } = secure;
            let transport = Arc::new(Mutex::new(transport));
            let (mut rx, mut tx) = tokio::io::split(inner);
            let mut req_bufs: HashMap<u32, Vec<u8>> = HashMap::new();
            while let Ok(Some(frame)) = read_frame_or_end(&mut rx, MAX_ATTACH_FRAME + 16).await {
                let mut plain = vec![0u8; frame.len().max(1)];
                let n = transport
                    .lock()
                    .unwrap()
                    .read_message(&frame, &mut plain)
                    .unwrap();
                let (ch, kind, payload) = decode_mux_frame(&plain[..n]).unwrap();
                match kind {
                    MUX_KIND_OPEN => {
                        req_bufs.insert(ch, Vec::new());
                    }
                    MUX_KIND_DATA => {
                        let buf = req_bufs.entry(ch).or_default();
                        buf.extend_from_slice(payload);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            let text = String::from_utf8_lossy(buf);
                            let mut range_slice = &server_bytes[..];
                            let mut status = "200 OK";
                            let mut content_range = String::new();
                            if let Some(line) = text
                                .lines()
                                .find(|l| l.to_ascii_lowercase().starts_with("range: bytes="))
                            {
                                let spec = line.split('=').nth(1).unwrap().trim();
                                let (a, b) = spec.split_once('-').unwrap();
                                let start: usize = a.parse().unwrap();
                                let end: usize = b.parse().unwrap();
                                range_slice = &server_bytes[start..=end];
                                status = "206 Partial Content";
                                content_range = format!(
                                    "Content-Range: bytes {start}-{end}/{}\r\n",
                                    server_bytes.len()
                                );
                            }
                            let head = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: video/mp4\r\n{content_range}Content-Length: {}\r\nConnection: close\r\n\r\n",
                                range_slice.len()
                            );
                            let mut raw_resp = head.into_bytes();
                            raw_resp.extend_from_slice(range_slice);
                            for chunk in raw_resp.chunks(MUX_SEGMENT) {
                                let plain_f = encode_mux_frame(ch, MUX_KIND_DATA, chunk);
                                let mut c = vec![0u8; plain_f.len() + 16];
                                let w = transport
                                    .lock()
                                    .unwrap()
                                    .write_message(&plain_f, &mut c)
                                    .unwrap();
                                write_frame(&mut tx, &c[..w]).await.unwrap();
                            }
                            let close_f = encode_mux_frame(ch, MUX_KIND_CLOSE, &[]);
                            let mut c = vec![0u8; close_f.len() + 16];
                            let w = transport
                                .lock()
                                .unwrap()
                                .write_message(&close_f, &mut c)
                                .unwrap();
                            write_frame(&mut tx, &c[..w]).await.unwrap();
                        }
                    }
                    _ => {}
                }
            }
        });

        let initiator = AttachInitiator::new(
            &client_priv,
            &machine_id.public_key,
            "mach-1",
            "sess-once",
            "epoch-1",
        )
        .unwrap();
        let (secure, _) = initiator.connect(client_io).await.unwrap();
        let mux = MediaMuxClient::connect(secure).await.unwrap();
        let (entry, token) = start_entry_with_mux("s-1".into(), "tok-remote".into(), mux)
            .await
            .unwrap();
        let port = entry.port;

        // 1st Range request (probe bytes=0-1) + 2nd Range seek (bytes=2000-2099) over the SAME single-use tunnel!
        for (range, expected) in [
            ("bytes=0-1", &file_bytes[0..=1]),
            ("bytes=2000-2099", &file_bytes[2000..=2099]),
        ] {
            let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let req = format!(
                "GET /{token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: {range}\r\nConnection: close\r\n\r\n"
            );
            tcp.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            tcp.read_to_end(&mut resp).await.unwrap();
            let split = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&resp[..split]);
            assert!(head.contains("206 Partial Content"), "{head}");
            assert!(
                head.to_ascii_lowercase()
                    .contains("referrer-policy: no-referrer"),
                "{head}"
            );
            assert_eq!(&resp[split + 4..], expected);
        }

        // Another app on the phone knows the port but not the secret: nothing reaches the machine.
        let opened = entry.mux.next_channel.load(Ordering::Relaxed);
        let guess = random_token();
        for stranger in ["", "tok-remote", guess.as_str()] {
            let answer = raw(port, stranger).await;
            assert!(answer.starts_with("HTTP/1.1 404"), "{stranger}: {answer}");
        }
        assert_eq!(entry.mux.next_channel.load(Ordering::Relaxed), opened);

        // Duplicate Host header must be rejected with 403.
        let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let dup = format!(
            "GET /{token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: evil.example\r\nConnection: close\r\n\r\n"
        );
        tcp.write_all(dup.as_bytes()).await.unwrap();
        let mut reader = tokio::io::BufReader::new(tcp);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert!(status_line.contains("403"), "{status_line}");

        // Stopping entry tears down the listener and mux cleanly.
        entry.stop();
        server.abort();
    }
}
