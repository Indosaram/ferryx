//! The companion's loopback-only dev-server preview.
//!
//! [`start_preview`] binds an ephemeral `127.0.0.1:0` listener (never a wildcard address) and serves
//! a sandboxed iframe from it. Every request is relayed, end to end encrypted, to the paired
//! machine: each local connection dials its own Noise IK stream through
//! [`attach_bridge::open_authenticated_stream`] and upgrades inside it to
//! `GET /api/v1/tunnel/tcp?preview=true&host=<loopback>&port=<port>&ticket=<single-use ticket>`,
//! which the machine connects to its own loopback dev server only. HTTP/1.1 bodies stream through
//! and WebSocket upgrades (Vite/Next/Webpack HMR) are spliced after the `101`.
//!
//! Isolation on the phone: the iframe first loads `/__ferryx_preview/enter#t=<token>`; the page
//! scrubs the fragment, posts the token from the exact loopback origin, and receives a host-only
//! `HttpOnly; SameSite=Strict` cookie. Any other app on the phone that finds the port gets `401`,
//! a request whose `Host` is not exactly `127.0.0.1:<port>` gets `403` (DNS rebinding), more than
//! `max_conns` connections get `503`, and a body over `max_body_bytes` gets `413`.
//!
//! Single-use socket tickets expire in seconds, so a site holds a small pool: the first comes with
//! [`start_preview`], and when the pool runs dry the site asks its owner for another
//! ([`PreviewEvents::ticket_needed`]), who answers with [`supply_ticket`].

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ferryx_attach_core::{AttachIdentity, WebSocketByteStream};
use http_body_util::{combinators::BoxBody, BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};

use crate::attach_bridge::{self, BridgeError, CommandError, StreamParams};

/// Cookies ignore the port, so every preview names its cookie after its own loopback port
/// (`ferryx_preview_auth_<port>`); two concurrent previews never overwrite each other's.
pub const AUTH_COOKIE_PREFIX: &str = "ferryx_preview_auth_";
pub const ENTER_PATH: &str = "/__ferryx_preview/enter";
pub const IDLE_TTL_MS: u64 = 600_000;
pub const MAX_CONNS: usize = 32;
pub const MAX_BODY_BYTES: u64 = 33_554_432;
const MAX_TOKEN_BODY: usize = 256;
const MAX_POOLED_TICKETS: usize = 64;
const TICKET_WAIT: Duration = Duration::from_secs(15);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_CHECK_MAX: Duration = Duration::from_secs(30);

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type ProxyBody = BoxBody<Bytes, BoxError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum PreviewError {
    #[error("Preview only reaches 127.0.0.1 or ::1 on the computer.")]
    TargetNotLoopback,
    #[error("The request was not valid.")]
    InvalidRequest,
    #[error("That preview is no longer running.")]
    NotFound,
    #[error("The preview could not get a fresh connection ticket.")]
    TicketUnavailable,
    #[error("The phone could not open a local preview port.")]
    BindFailed,
    #[error("{0}")]
    Upstream(BridgeError),
}

impl PreviewError {
    pub fn code(self) -> &'static str {
        match self {
            Self::TargetNotLoopback => "PREVIEW_TARGET_NOT_LOOPBACK",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::NotFound => "PREVIEW_NOT_FOUND",
            Self::TicketUnavailable => "PREVIEW_TICKET_UNAVAILABLE",
            Self::BindFailed => "PREVIEW_BIND_FAILED",
            Self::Upstream(error) => error.code(),
        }
    }
}

impl From<BridgeError> for PreviewError {
    fn from(error: BridgeError) -> Self {
        Self::Upstream(error)
    }
}

impl From<PreviewError> for CommandError {
    fn from(error: PreviewError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

/// The same rule as the machine's `tcp_forward::validate_preview_target`: only the canonical
/// loopback literals, never a hostname (`localhost` included), so nothing here resolves DNS.
pub fn validate_preview_target(host: &str, port: u16) -> Result<SocketAddr, PreviewError> {
    if port == 0 {
        return Err(PreviewError::TargetNotLoopback);
    }
    let trimmed = host.trim();
    let literal = match trimmed
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
    {
        Some("::1") => "::1",
        Some(_) => return Err(PreviewError::TargetNotLoopback),
        None => trimmed,
    };
    let ip = match literal {
        "127.0.0.1" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "::1" => IpAddr::V6(Ipv6Addr::LOCALHOST),
        _ => return Err(PreviewError::TargetNotLoopback),
    };
    Ok(SocketAddr::new(ip, port))
}

fn is_ticket(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn digest(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

/// Compares two digests without an early exit, so timing reveals nothing about the prefix.
fn same_digest(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Single-use socket tickets for one site.
pub struct TicketPool {
    queue: Mutex<VecDeque<String>>,
    arrived: Notify,
    request_more: Box<dyn Fn() + Send + Sync>,
}

impl TicketPool {
    pub fn new(initial: Option<String>, request_more: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            queue: Mutex::new(
                initial
                    .into_iter()
                    .filter(|ticket| is_ticket(ticket))
                    .collect(),
            ),
            arrived: Notify::new(),
            request_more: Box::new(request_more),
        }
    }

    pub fn supply(&self, ticket: String) -> Result<(), PreviewError> {
        if !is_ticket(&ticket) {
            return Err(PreviewError::InvalidRequest);
        }
        {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.len() >= MAX_POOLED_TICKETS {
                queue.pop_front();
            }
            queue.push_back(ticket);
        }
        self.arrived.notify_waiters();
        Ok(())
    }

    fn pop(&self) -> Option<String> {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    pub async fn take(&self) -> Result<String, PreviewError> {
        let deadline = tokio::time::Instant::now() + TICKET_WAIT;
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            // Registered before the check, so a ticket supplied in between still wakes us.
            arrived.as_mut().enable();
            if let Some(ticket) = self.pop() {
                return Ok(ticket);
            }
            (self.request_more)();
            if tokio::time::timeout_at(deadline, arrived).await.is_err() {
                return Err(PreviewError::TicketUnavailable);
            }
        }
    }
}

/// A byte pipe to the target dev server.
pub trait UpstreamIo: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> UpstreamIo for T {}

pub type UpstreamFuture =
    Pin<Box<dyn Future<Output = Result<Box<dyn UpstreamIo>, DialError>> + Send>>;

/// Why a connection to the dev server was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialError {
    /// The machine answered; nothing on it listens at the port.
    NotListening,
    Failed(PreviewError),
}

impl DialError {
    fn code(self) -> &'static str {
        match self {
            Self::NotListening => "PREVIEW_NOT_LISTENING",
            Self::Failed(error) => error.code(),
        }
    }
}

impl From<PreviewError> for DialError {
    fn from(error: PreviewError) -> Self {
        Self::Failed(error)
    }
}

/// A pipe whose end is an error once `cut` is set. Without it a body that states no length, which
/// only its end completes, looks whole when the tunnel was cut in the middle of it.
pub(crate) struct CutReported<S> {
    io: S,
    cut: Arc<AtomicBool>,
}

impl<S> CutReported<S> {
    pub(crate) fn new(io: S, cut: Arc<AtomicBool>) -> Self {
        Self { io, cut }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CutReported<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let read = Pin::new(&mut this.io).poll_read(cx, buffer);
        let ended = matches!(read, Poll::Ready(Ok(())))
            && buffer.filled().len() == before
            && buffer.remaining() > 0;
        if ended && this.cut.load(Ordering::SeqCst) {
            return Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()));
        }
        read
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CutReported<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// Opens one upstream connection per local connection.
pub trait UpstreamDialer: Send + Sync + 'static {
    fn dial(&self) -> UpstreamFuture;
}

/// The gateway upgrade the machine answers inside the encrypted stream.
pub fn preview_forward_url(target: SocketAddr, ticket: &str) -> String {
    format!(
        "ws://localhost/api/v1/tunnel/tcp?preview=true&host={}&port={}&ticket={ticket}",
        target.ip(),
        target.port()
    )
}

/// The production dialer: a fresh authenticated Noise IK stream per connection.
///
/// A dev server on "localhost" may listen on `127.0.0.1` or on `::1` only, and the machine takes
/// literals. So a `127.0.0.1` that nothing answers on is followed by `::1`, which is then kept.
pub struct TunnelDialer {
    pub params: StreamParams,
    pub identity: AttachIdentity,
    pub target: SocketAddr,
    pub tickets: Arc<TicketPool>,
    pub pin_dir: PathBuf,
    /// Set while the dev server answers on `::1` and not on `127.0.0.1`.
    pub on_v6: Arc<AtomicBool>,
}

impl UpstreamDialer for TunnelDialer {
    fn dial(&self) -> UpstreamFuture {
        let v6 = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), self.target.port());
        if self.target.is_ipv6() {
            return self.dial_to(v6);
        }
        let v6_first = self.on_v6.load(Ordering::Relaxed);
        let (one, other) = if v6_first {
            (self.dial_to(v6), self.dial_to(self.target))
        } else {
            (self.dial_to(self.target), self.dial_to(v6))
        };
        let on_v6 = Arc::clone(&self.on_v6);
        Box::pin(async move {
            match one.await {
                Err(DialError::NotListening) => {
                    let io = other.await?;
                    on_v6.store(!v6_first, Ordering::Relaxed);
                    Ok(io)
                }
                answer => answer,
            }
        })
    }
}

impl TunnelDialer {
    fn dial_to(&self, target: SocketAddr) -> UpstreamFuture {
        let params = self.params.clone();
        let identity = self.identity.clone();
        let tickets = Arc::clone(&self.tickets);
        let pin_dir = self.pin_dir.clone();
        Box::pin(async move {
            let ticket = tickets.take().await?;
            let secure =
                attach_bridge::open_authenticated_stream(&params, &identity, UPSTREAM_TIMEOUT)
                    .await
                    .map_err(PreviewError::Upstream)?;
            let (machine_id, epoch, key) = (
                params.machine_id.clone(),
                params.enrollment_epoch.clone(),
                params.pinned_machine_attach_public_key.clone(),
            );
            tokio::task::spawn_blocking(move || {
                attach_bridge::record_pin(&pin_dir, &machine_id, &epoch, &key)
            })
            .await
            .map_err(|_| PreviewError::Upstream(BridgeError::StoreFailed))?
            .map_err(PreviewError::Upstream)?;
            let pipe = attach_bridge::secure_byte_stream(secure);
            let (socket, _) = tokio::time::timeout(
                UPSTREAM_TIMEOUT,
                tokio_tungstenite::client_async(preview_forward_url(target, &ticket), pipe),
            )
            .await
            .map_err(|_| PreviewError::Upstream(BridgeError::Timeout))?
            .map_err(|error| refused_by_machine(&error))?;
            let stream = WebSocketByteStream::new(socket);
            let cut = stream.cut_flag();
            Ok(Box::new(CutReported::new(stream, cut)) as Box<dyn UpstreamIo>)
        })
    }
}

/// The machine answers the upgrade with 502 when its own connection to the dev server fails.
fn refused_by_machine(error: &tokio_tungstenite::tungstenite::Error) -> DialError {
    match error {
        tokio_tungstenite::tungstenite::Error::Http(answer) if answer.status() == 502 => {
            DialError::NotListening
        }
        _ => PreviewError::Upstream(BridgeError::Unreachable).into(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewConfig {
    pub idle_ttl_ms: u64,
    pub max_conns: usize,
    pub max_body_bytes: u64,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            idle_ttl_ms: IDLE_TTL_MS,
            max_conns: MAX_CONNS,
            max_body_bytes: MAX_BODY_BYTES,
        }
    }
}

struct Site {
    site_id: String,
    port: u16,
    target: SocketAddr,
    config: PreviewConfig,
    token_hash: [u8; 32],
    cookie: String,
    cookie_hash: [u8; 32],
    created_at_ms: u64,
    last_active_ms: AtomicU64,
    active_conns: AtomicUsize,
    dialer: Arc<dyn UpstreamDialer>,
    tickets: Option<Arc<TicketPool>>,
    shutdown: Notify,
}

impl Site {
    fn local_origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn auth_cookie(&self) -> String {
        format!("{AUTH_COOKIE_PREFIX}{}", self.port)
    }

    fn touch(&self) {
        self.last_active_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn is_idle(&self, now: u64) -> bool {
        self.active_conns.load(Ordering::Acquire) == 0
            && now.saturating_sub(self.last_active_ms.load(Ordering::Relaxed))
                >= self.config.idle_ttl_ms
    }

    fn cookie_matches(&self, headers: &HeaderMap) -> bool {
        let name = self.auth_cookie();
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().strip_prefix(name.as_str())?.strip_prefix('='))
            .any(|value| same_digest(&digest(value.as_bytes()), &self.cookie_hash))
    }
}

struct ConnectionSlot(Arc<Site>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

/// A spawned task that dies with its owner, so stopping a site also ends its upgraded sockets.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct ConnectionTasks(Mutex<Vec<AbortOnDrop>>);

impl ConnectionTasks {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(AbortOnDrop(tokio::spawn(task)));
    }

    fn take(&self) -> Vec<AbortOnDrop> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

type UpstreamSlot = Arc<tokio::sync::Mutex<Option<SendRequest<ProxyBody>>>>;

/// What `preview_start` answers. `url` carries the entry token in its fragment, which the
/// browser never sends over the network.
#[derive(Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct StartedPreview {
    pub site_id: String,
    pub port: u16,
    pub host: String,
    pub url: String,
}

impl std::fmt::Debug for StartedPreview {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StartedPreview")
            .field("site_id", &self.site_id)
            .field("port", &self.port)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSummary {
    pub site_id: String,
    pub port: u16,
    pub target_host: String,
    pub target_port: u16,
    pub active_conns: u32,
    pub created_at_ms: u64,
    pub last_active_ms: u64,
}

struct SiteEntry {
    site: Arc<Site>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub struct PreviewRegistry {
    sites: Mutex<HashMap<String, SiteEntry>>,
}

impl PreviewRegistry {
    pub async fn start(
        self: &Arc<Self>,
        site_id: String,
        target: SocketAddr,
        dialer: Arc<dyn UpstreamDialer>,
        tickets: Option<Arc<TicketPool>>,
        config: PreviewConfig,
    ) -> Result<StartedPreview, PreviewError> {
        let target = validate_preview_target(&target.ip().to_string(), target.port())?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| PreviewError::BindFailed)?;
        let port = listener
            .local_addr()
            .map_err(|_| PreviewError::BindFailed)?
            .port();
        let token = random_token();
        let cookie = random_token();
        let now = now_ms();
        let site = Arc::new(Site {
            site_id: site_id.clone(),
            port,
            target,
            config,
            token_hash: digest(token.as_bytes()),
            cookie_hash: digest(cookie.as_bytes()),
            cookie,
            created_at_ms: now,
            last_active_ms: AtomicU64::new(now),
            active_conns: AtomicUsize::new(0),
            dialer,
            tickets,
            shutdown: Notify::new(),
        });
        let task = tokio::spawn(serve_site(
            listener,
            Arc::clone(&site),
            Arc::downgrade(self),
        ));
        let previous = self
            .sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(site_id.clone(), SiteEntry { site, task });
        if let Some(previous) = previous {
            previous.task.abort();
        }
        Ok(StartedPreview {
            site_id,
            port,
            host: format!("127.0.0.1:{port}"),
            url: format!("http://127.0.0.1:{port}{ENTER_PATH}#t={token}"),
        })
    }

    fn forget(&self, site_id: &str) {
        self.sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(site_id);
    }

    /// Stops one site; its listener and every connection are gone when this returns.
    pub async fn stop(&self, site_id: &str) -> bool {
        let entry = self
            .sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(site_id);
        match entry {
            Some(entry) => {
                entry.task.abort();
                let _ = entry.task.await;
                true
            }
            None => false,
        }
    }

    /// Stops every site (app backgrounded, machine disconnected, sheet closed).
    pub async fn stop_all(&self) {
        let entries: Vec<SiteEntry> = self
            .sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            entry.task.abort();
            let _ = entry.task.await;
        }
    }

    pub fn list(&self) -> Vec<PreviewSummary> {
        let mut summaries: Vec<PreviewSummary> = self
            .sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|entry| PreviewSummary {
                site_id: entry.site.site_id.clone(),
                port: entry.site.port,
                target_host: entry.site.target.ip().to_string(),
                target_port: entry.site.target.port(),
                active_conns: u32::try_from(entry.site.active_conns.load(Ordering::Acquire))
                    .unwrap_or(u32::MAX),
                created_at_ms: entry.site.created_at_ms,
                last_active_ms: entry.site.last_active_ms.load(Ordering::Relaxed),
            })
            .collect();
        summaries.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.site_id.cmp(&b.site_id))
        });
        summaries
    }

    pub fn supply_ticket(&self, site_id: &str, ticket: String) -> Result<(), PreviewError> {
        let tickets = self
            .sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(site_id)
            .and_then(|entry| entry.site.tickets.clone())
            .ok_or(PreviewError::NotFound)?;
        tickets.supply(ticket)
    }
}

async fn reject_busy(mut tcp: TcpStream) {
    let _ = tcp
        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: 18\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nPREVIEW_CONNS_FULL")
        .await;
    let _ = tcp.shutdown().await;
}

async fn serve_site(listener: TcpListener, site: Arc<Site>, registry: Weak<PreviewRegistry>) {
    let mut connections = JoinSet::new();
    let check_every =
        Duration::from_millis((site.config.idle_ttl_ms / 4).max(1)).min(IDLE_CHECK_MAX);
    let mut idle_check = tokio::time::interval(check_every);
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, _)) = accepted else { continue };
                if site.active_conns.load(Ordering::Acquire) >= site.config.max_conns {
                    connections.spawn(reject_busy(tcp));
                    continue;
                }
                site.active_conns.fetch_add(1, Ordering::AcqRel);
                site.touch();
                let slot = ConnectionSlot(Arc::clone(&site));
                connections.spawn(serve_connection(tcp, Arc::clone(&site), slot));
            }
            _ = idle_check.tick() => {
                if site.is_idle(now_ms()) {
                    break;
                }
            }
            _ = site.shutdown.notified() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    connections.shutdown().await;
    if let Some(registry) = registry.upgrade() {
        registry.forget(&site.site_id);
    }
}

async fn serve_connection(tcp: TcpStream, site: Arc<Site>, _slot: ConnectionSlot) {
    let _ = tcp.set_nodelay(true);
    let tasks = Arc::new(ConnectionTasks::default());
    let upstream: UpstreamSlot = Arc::default();
    let service = {
        let tasks = Arc::clone(&tasks);
        hyper::service::service_fn(move |request| {
            let site = Arc::clone(&site);
            let upstream = Arc::clone(&upstream);
            let tasks = Arc::clone(&tasks);
            async move { Ok::<_, Infallible>(handle(request, &site, &upstream, &tasks).await) }
        })
    };
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tcp), service)
        .with_upgrades()
        .await;
    // Upgraded sockets outlive the HTTP exchange; keep counting the connection until they end.
    for mut task in tasks.take() {
        let _ = (&mut task.0).await;
    }
}

fn full(body: impl Into<Bytes>) -> ProxyBody {
    Full::new(body.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
}

fn plain(status: StatusCode, code: &'static str) -> Response<ProxyBody> {
    let mut response = Response::new(full(code));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Whether a person waits for a page, so that a failure has to be one too.
fn wants_page(request: &Request<Incoming>) -> bool {
    request.method() == Method::GET
        && request
            .headers()
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|accept| accept.contains("text/html"))
}

/// What the preview answers when the dev server cannot: a page that says what to do, or the bare
/// code for anything that is not a page.
fn failed(code: &'static str, page: bool, port: u16) -> Response<ProxyBody> {
    let mut response = plain(StatusCode::BAD_GATEWAY, code);
    if !page {
        return response;
    }
    let (title, advice) = match code {
        "PREVIEW_NOT_LISTENING" => (
            format!("Nothing answers on port {port}"),
            "Start the dev server on your computer, then try again.",
        ),
        "PREVIEW_UPSTREAM_FAILED" | "PREVIEW_UPSTREAM_CLOSED" => (
            format!("The server on port {port} ended the connection"),
            "It may have stopped or be starting again. Check it on your computer, then try again.",
        ),
        "MACHINE_KEY_CHANGED" | "UNAUTHENTICATED" => (
            "Your computer did not accept this phone".to_owned(),
            "Stop the preview and start it again.",
        ),
        _ => (
            "Your computer cannot be reached".to_owned(),
            "Check that it is on and connected, then try again.",
        ),
    };
    *response.body_mut() = full(format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="light dark"><title>{title}</title>
<style>body{{font:1.0625rem/1.5 system-ui,sans-serif;margin:0;padding:3rem 1.25rem}}
h1{{font-size:1.375rem;line-height:1.3}}button{{font:inherit;min-height:3rem;padding:0 1.25rem}}
small{{opacity:.7}}</style></head><body><h1>{title}</h1><p>{advice}</p>
<p><button onclick="location.reload()">Try again</button></p>
<p><small>{code}</small></p></body></html>"#
    ));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

const ENTER_PAGE: &str = concat!(
    "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\">",
    "<title>Preview</title></head><body><script>",
    "(function(){var m=/^#t=([A-Za-z0-9_-]{16,128})$/.exec(location.hash);",
    "history.replaceState(null,\"\",location.pathname);",
    "function fail(){document.body.textContent=\"This preview link has expired.\";}",
    "if(!m){fail();return;}",
    "fetch(location.pathname,{method:\"POST\",credentials:\"same-origin\",",
    "headers:{\"Content-Type\":\"text/plain\"},body:m[1]})",
    ".then(function(r){if(r.ok){location.replace(\"/\");}else{fail();}},fail);})();",
    "</script></body></html>"
);

async fn enter(request: Request<Incoming>, site: &Site) -> Response<ProxyBody> {
    match *request.method() {
        Method::GET => {
            let mut response = Response::new(full(ENTER_PAGE));
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'",
                ),
            );
            response
        }
        Method::POST => {
            let origin_ok = request
                .headers()
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|origin| origin == site.local_origin());
            if !origin_ok {
                return plain(StatusCode::FORBIDDEN, "PREVIEW_ORIGIN_MISMATCH");
            }
            let Ok(body) = Limited::new(request.into_body(), MAX_TOKEN_BODY)
                .collect()
                .await
            else {
                return plain(StatusCode::PAYLOAD_TOO_LARGE, "PREVIEW_TOKEN_TOO_LARGE");
            };
            let token = body.to_bytes();
            if !same_digest(&digest(token.trim_ascii()), &site.token_hash) {
                return plain(StatusCode::UNAUTHORIZED, "PREVIEW_AUTH_REQUIRED");
            }
            let mut response = Response::new(full(Bytes::new()));
            *response.status_mut() = StatusCode::NO_CONTENT;
            let cookie = format!(
                "{}={}; HttpOnly; SameSite=Strict; Path=/",
                site.auth_cookie(),
                site.cookie
            );
            match HeaderValue::from_str(&cookie) {
                Ok(value) => {
                    response.headers_mut().insert(header::SET_COOKIE, value);
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    response
                }
                Err(_) => plain(StatusCode::INTERNAL_SERVER_ERROR, "PREVIEW_COOKIE_FAILED"),
            }
        }
        _ => plain(StatusCode::METHOD_NOT_ALLOWED, "PREVIEW_METHOD_NOT_ALLOWED"),
    }
}

async fn handle(
    request: Request<Incoming>,
    site: &Arc<Site>,
    upstream: &UpstreamSlot,
    tasks: &Arc<ConnectionTasks>,
) -> Response<ProxyBody> {
    site.touch();
    let expected_host = format!("127.0.0.1:{}", site.port);
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if host != Some(expected_host.as_str()) {
        return plain(StatusCode::FORBIDDEN, "PREVIEW_HOST_MISMATCH");
    }
    if request.uri().path() == ENTER_PATH {
        return enter(request, site).await;
    }
    if !site.cookie_matches(request.headers()) {
        return plain(StatusCode::UNAUTHORIZED, "PREVIEW_AUTH_REQUIRED");
    }
    // A service worker registered from the preview origin could serve stale or foreign content
    // after the site stops; its script fetch carries this header.
    if request.headers().contains_key("service-worker") {
        return plain(StatusCode::FORBIDDEN, "PREVIEW_SERVICE_WORKER_BLOCKED");
    }
    let declared_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if declared_length.is_some_and(|length| length > site.config.max_body_bytes) {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "PREVIEW_BODY_TOO_LARGE");
    }
    forward(request, site, upstream, tasks).await
}

fn target_authority(target: SocketAddr) -> String {
    target.to_string()
}

fn rewrite_request_headers(headers: &mut HeaderMap, site: &Site) {
    let authority = target_authority(site.target);
    if let Ok(value) = HeaderValue::from_str(&authority) {
        headers.insert(header::HOST, value);
    }
    let local_origin = site.local_origin();
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        == Some(local_origin.as_str())
    {
        if let Ok(value) = HeaderValue::from_str(&format!("http://{authority}")) {
            headers.insert(header::ORIGIN, value);
        }
    }
    let remaining: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        // No preview's credential, this one's or a sibling port's, ever reaches a dev server.
        .filter(|pair| !pair.is_empty() && !pair.starts_with(AUTH_COOKIE_PREFIX))
        .map(str::to_owned)
        .collect();
    headers.remove(header::COOKIE);
    if !remaining.is_empty() {
        if let Ok(value) = HeaderValue::from_str(&remaining.join("; ")) {
            headers.insert(header::COOKIE, value);
        }
    }
}

fn harden_response_headers(headers: &mut HeaderMap, site: &Site) {
    if headers
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_some_and(|value| value.as_bytes() == b"*")
    {
        headers.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    }
    headers.remove("service-worker-allowed");
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    let port = site.port;
    if let Ok(policy) = HeaderValue::from_str(&format!(
        "connect-src 'self' http://127.0.0.1:{port} ws://127.0.0.1:{port}"
    )) {
        headers.append(header::CONTENT_SECURITY_POLICY, policy);
    }
    let target_origin = format!("http://{}", target_authority(site.target));
    let rewritten = headers
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| location.strip_prefix(&target_origin))
        .map(|rest| format!("{}{rest}", site.local_origin()));
    if let Some(location) = rewritten.and_then(|location| HeaderValue::from_str(&location).ok()) {
        headers.insert(header::LOCATION, location);
    }
}

async fn upstream_sender(
    site: &Site,
    tasks: &ConnectionTasks,
) -> Result<SendRequest<ProxyBody>, DialError> {
    let io = site.dialer.dial().await?;
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|_| PreviewError::Upstream(BridgeError::Unreachable))?;
    tasks.spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    Ok(sender)
}

async fn forward(
    mut request: Request<Incoming>,
    site: &Arc<Site>,
    upstream: &UpstreamSlot,
    tasks: &Arc<ConnectionTasks>,
) -> Response<ProxyBody> {
    let local_upgrade = request
        .headers()
        .contains_key(header::UPGRADE)
        .then(|| hyper::upgrade::on(&mut request));
    let page = wants_page(&request);
    let fail = |code| failed(code, page, site.target.port());
    let (mut parts, body) = request.into_parts();
    rewrite_request_headers(&mut parts.headers, site);
    let limit = usize::try_from(site.config.max_body_bytes).unwrap_or(usize::MAX);
    let outgoing = Request::from_parts(parts, Limited::new(body, limit).boxed());

    let mut slot = upstream.lock().await;
    if slot.as_ref().is_none_or(|sender| sender.is_closed()) {
        match upstream_sender(site, tasks).await {
            Ok(sender) => *slot = Some(sender),
            Err(error) => {
                if matches!(
                    error,
                    DialError::Failed(PreviewError::Upstream(
                        BridgeError::MachineKeyChanged | BridgeError::Unauthenticated
                    ))
                ) {
                    // The machine no longer proves who it is: the whole site goes, not one request.
                    site.shutdown.notify_one();
                }
                return fail(error.code());
            }
        }
    }
    let Some(sender) = slot.as_mut() else {
        return fail("PREVIEW_UPSTREAM_CLOSED");
    };
    if sender.ready().await.is_err() {
        *slot = None;
        return fail("PREVIEW_UPSTREAM_CLOSED");
    }
    let mut response = match sender.send_request(outgoing).await {
        Ok(response) => response,
        Err(_) => {
            *slot = None;
            return fail("PREVIEW_UPSTREAM_FAILED");
        }
    };
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        // The upstream connection now belongs to the upgraded socket.
        *slot = None;
        let upstream_upgrade = hyper::upgrade::on(&mut response);
        if let Some(local_upgrade) = local_upgrade {
            tasks.spawn(async move {
                if let (Ok(local), Ok(remote)) = tokio::join!(local_upgrade, upstream_upgrade) {
                    let mut local = TokioIo::new(local);
                    let mut remote = TokioIo::new(remote);
                    let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                }
            });
        }
    }
    drop(slot);
    let (mut parts, body) = response.into_parts();
    harden_response_headers(&mut parts.headers, site);
    Response::from_parts(
        parts,
        body.map_err(|error| Box::new(error) as BoxError).boxed(),
    )
}

static REGISTRY: LazyLock<Arc<PreviewRegistry>> = LazyLock::new(Arc::default);

/// [`start_preview`] arguments, as `ui/src/remote/MobileDevPreviewSheet.tsx` sends them.
#[derive(Clone, Deserialize, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct PreviewStartRequest {
    pub machine_id: String,
    pub target_host: String,
    pub target_port: u16,
    #[serde(default)]
    pub relay_origin: Option<String>,
    pub session_id: String,
    pub enrollment_epoch: String,
    pub pinned_machine_attach_public_key: String,
    pub preview_socket_ticket: String,
    #[serde(default)]
    pub direct_ws_url: Option<String>,
}

impl std::fmt::Debug for PreviewStartRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreviewStartRequest")
            .field("machine_id", &self.machine_id)
            .field("target_host", &self.target_host)
            .field("target_port", &self.target_port)
            .field("relay_origin", &self.relay_origin)
            .field("session_id", &self.session_id)
            .field("enrollment_epoch", &self.enrollment_epoch)
            .field(
                "pinned_machine_attach_public_key",
                &self.pinned_machine_attach_public_key,
            )
            .field("preview_socket_ticket", &"[REDACTED]")
            .field("direct_ws_url", &self.direct_ws_url)
            .finish()
    }
}

/// What a running preview asks of the page that started it.
#[uniffi::export(with_foreign)]
pub trait PreviewEvents: Send + Sync {
    /// The site ran out of single-use tickets; answer with one through [`supply_ticket`].
    fn ticket_needed(&self, site_id: String);
}

/// Binds a loopback listener for the dev server `request` names. The keys and pins are in `dir`.
pub async fn start_preview(
    dir: &Path,
    request: PreviewStartRequest,
    events: Arc<dyn PreviewEvents>,
) -> Result<StartedPreview, PreviewError> {
    let target = validate_preview_target(&request.target_host, request.target_port)?;
    if !is_ticket(&request.preview_socket_ticket) {
        return Err(PreviewError::InvalidRequest);
    }
    let params = StreamParams {
        machine_id: request.machine_id,
        session_id: request.session_id,
        enrollment_epoch: request.enrollment_epoch,
        pinned_machine_attach_public_key: request.pinned_machine_attach_public_key,
        relay_origin: request.relay_origin,
        direct_ws_url: request.direct_ws_url,
    };
    attach_bridge::tunnel_target(&params)?;
    let identity = attach_bridge::device_identity(dir).await?;
    attach_bridge::pin_store(dir, &params, attach_bridge::check_pin).await?;
    let site_id = random_token();
    let tickets = {
        let site_id = site_id.clone();
        Arc::new(TicketPool::new(
            Some(request.preview_socket_ticket),
            move || events.ticket_needed(site_id.clone()),
        ))
    };
    let dialer = Arc::new(TunnelDialer {
        params,
        identity,
        target,
        tickets: Arc::clone(&tickets),
        pin_dir: dir.to_owned(),
        on_v6: Arc::default(),
    });
    REGISTRY
        .start(
            site_id,
            target,
            dialer,
            Some(tickets),
            PreviewConfig::default(),
        )
        .await
}

/// Stops one site; `false` when it was not running.
pub async fn stop_preview(site_id: &str) -> bool {
    REGISTRY.stop(site_id).await
}

pub async fn stop_all_previews() {
    REGISTRY.stop_all().await;
}

pub fn list_previews() -> Vec<PreviewSummary> {
    REGISTRY.list()
}

pub fn supply_ticket(site_id: &str, ticket: String) -> Result<(), PreviewError> {
    REGISTRY.supply_ticket(site_id, ticket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attach_bridge::{test_machine, DIRECT_ATTACH_SESSION_ID};
    use ferryx_attach_core::generate_attach_identity;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, DuplexStream};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn only_literal_loopback_targets_are_forwarded() {
        assert_eq!(
            validate_preview_target("127.0.0.1", 5173)
                .unwrap()
                .to_string(),
            "127.0.0.1:5173"
        );
        assert_eq!(
            validate_preview_target("::1", 3000).unwrap().to_string(),
            "[::1]:3000"
        );
        assert_eq!(
            validate_preview_target("[::1]", 3000).unwrap().to_string(),
            "[::1]:3000"
        );
        for host in [
            "localhost",
            "169.254.169.254",
            "0.0.0.0",
            "10.0.0.1",
            "127.0.0.2",
            "example.com",
            "[::2]",
            "::ffff:127.0.0.1",
            "",
        ] {
            assert_eq!(
                validate_preview_target(host, 8080),
                Err(PreviewError::TargetNotLoopback),
                "{host}"
            );
        }
        assert_eq!(
            validate_preview_target("127.0.0.1", 0),
            Err(PreviewError::TargetNotLoopback)
        );
    }

    struct NeverDialer;

    impl UpstreamDialer for NeverDialer {
        fn dial(&self) -> UpstreamFuture {
            Box::pin(async { Err(PreviewError::Upstream(BridgeError::Unreachable).into()) })
        }
    }

    async fn read_head(tcp: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if tcp.read(&mut byte).await.unwrap_or(0) == 0 {
                break;
            }
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    /// A dev server on the "machine": plain HTTP assets that echo what they received, and a
    /// WebSocket echo standing in for HMR.
    async fn spawn_dev_server() -> SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind dev");
        let addr = listener.local_addr().expect("dev addr");
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let head = read_head(&mut tcp).await;
                    if header_value(&head, "upgrade")
                        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
                    {
                        let key = header_value(&head, "sec-websocket-key")
                            .unwrap_or_default()
                            .to_owned();
                        let accept = derive_accept_key(key.as_bytes());
                        let reply = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        if tcp.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                        let mut socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
                            tcp,
                            Role::Server,
                            None,
                        )
                        .await;
                        while let Some(Ok(message)) = socket.next().await {
                            if (message.is_text() || message.is_binary())
                                && socket.send(message).await.is_err()
                            {
                                break;
                            }
                        }
                        return;
                    }
                    let body = format!(
                        "export const hmr = 1; // host={} cookie={}",
                        header_value(&head, "host").unwrap_or("-"),
                        header_value(&head, "cookie").unwrap_or("-"),
                    );
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nAccess-Control-Allow-Origin: *\r\nService-Worker-Allowed: /\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(reply.as_bytes()).await;
                    let _ = tcp.shutdown().await;
                });
            }
        });
        addr
    }

    /// Notes what the upgrade asked for. The error type is the trait's.
    struct RecordUri(Arc<Mutex<Option<String>>>);

    impl tokio_tungstenite::tungstenite::handshake::server::Callback for RecordUri {
        fn on_request(
            self,
            request: &tokio_tungstenite::tungstenite::handshake::server::Request,
            response: tokio_tungstenite::tungstenite::handshake::server::Response,
        ) -> Result<
            tokio_tungstenite::tungstenite::handshake::server::Response,
            tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
        > {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(request.uri().to_string());
            Ok(response)
        }
    }

    /// The machine's gateway inside the secure pipe: accepts only the preview upgrade for the dev
    /// server, then splices the websocket to it.
    async fn gateway(pipe: DuplexStream, dev: SocketAddr, seen: Arc<Mutex<Vec<String>>>) {
        let captured = Arc::new(Mutex::new(None::<String>));
        let callback = RecordUri(Arc::clone(&captured));
        let Ok(socket) = tokio_tungstenite::accept_hdr_async(pipe, callback).await else {
            return;
        };
        let Some(uri) = captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        seen.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(uri.clone());
        let expected = format!(
            "/api/v1/tunnel/tcp?preview=true&host=127.0.0.1&port={}&ticket=",
            dev.port()
        );
        if !uri.starts_with(&expected) {
            return;
        }
        let Ok(mut tcp) = TcpStream::connect(dev).await else {
            return;
        };
        let mut socket = WebSocketByteStream::new(socket);
        let _ = tokio::io::copy_bidirectional(&mut socket, &mut tcp).await;
    }

    async fn raw(port: u16, request: String) -> String {
        let mut tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect proxy");
        tcp.write_all(request.as_bytes()).await.expect("write");
        let mut out = Vec::new();
        let _ = tcp.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    fn status(response: &str) -> u16 {
        response
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }

    /// How the machine's end of the tunnel goes away after half a body.
    #[derive(Clone, Copy)]
    enum TunnelEnd {
        Finished,
        ClosedWithCode,
        Dropped,
    }

    /// Answers one request with a body that states no length, then ends the tunnel as told.
    async fn lengthless_gateway(pipe: DuplexStream, end: TunnelEnd) {
        let Ok(mut socket) = tokio_tungstenite::accept_async(pipe).await else {
            return;
        };
        if socket.next().await.is_none() {
            return;
        }
        let answer =
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\npart one";
        socket
            .send(Message::Binary(answer.as_bytes().to_vec().into()))
            .await
            .expect("answer");
        match end {
            TunnelEnd::Finished => socket.close(None).await.expect("close"),
            TunnelEnd::ClosedWithCode => socket
                .close(Some(CloseFrame {
                    code: CloseCode::Away,
                    reason: "relay restarting".into(),
                }))
                .await
                .expect("close"),
            TunnelEnd::Dropped => return,
        }
        while socket.next().await.is_some_and(|message| message.is_ok()) {}
    }

    /// The raw answer a browser with the cookie gets for a body without a length.
    async fn lengthless_answer(end: TunnelEnd) -> String {
        let machine = generate_attach_identity();
        let addr = test_machine::spawn(machine.clone(), "m1", "1", move |pipe| {
            lengthless_gateway(pipe, end)
        })
        .await;
        let pins = tempfile::tempdir().expect("pins");
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, 5173));
        let tickets = Arc::new(TicketPool::new(Some("ticket".into()), || {}));
        let dialer = Arc::new(TunnelDialer {
            params: StreamParams {
                machine_id: "m1".into(),
                session_id: DIRECT_ATTACH_SESSION_ID.into(),
                enrollment_epoch: "1".into(),
                pinned_machine_attach_public_key: machine.public_key.clone(),
                relay_origin: None,
                direct_ws_url: Some(format!("ws://{addr}")),
            },
            identity: generate_attach_identity(),
            target,
            tickets: Arc::clone(&tickets),
            pin_dir: pins.path().to_path_buf(),
            on_v6: Arc::default(),
        });
        let registry = Arc::new(PreviewRegistry::default());
        let started = registry
            .start(
                "site-cut".into(),
                target,
                dialer,
                Some(tickets),
                PreviewConfig::default(),
            )
            .await
            .expect("start");
        let (port, host) = (started.port, started.host);
        let token = started.url.split_once("#t=").expect("token").1;
        let entered = raw(
            port,
            format!(
                "POST {ENTER_PATH} HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token}",
                token.len()
            ),
        )
        .await;
        let cookie = header_value(&entered, "set-cookie")
            .and_then(|value| value.split(';').next())
            .expect("cookie");
        raw(
            port,
            format!(
                "GET /stream HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_complete_only_when_the_machine_finished_it() {
        const LAST_CHUNK: &str = "\r\n0\r\n\r\n";
        let finished = lengthless_answer(TunnelEnd::Finished).await;
        assert!(finished.contains("part one"), "{finished}");
        assert!(finished.ends_with(LAST_CHUNK), "{finished}");
        for end in [TunnelEnd::ClosedWithCode, TunnelEnd::Dropped] {
            let cut = lengthless_answer(end).await;
            assert!(cut.contains("part one"), "{cut}");
            assert!(!cut.ends_with(LAST_CHUNK), "{cut}");
        }
    }

    #[tokio::test]
    async fn the_proxy_serves_http_and_hmr_over_a_real_noise_ik_tunnel_and_refuses_strangers() {
        let dev = spawn_dev_server().await;
        let machine = generate_attach_identity();
        let device = generate_attach_identity();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let gateway_seen = Arc::clone(&seen);
        let machine_addr = test_machine::spawn(machine.clone(), "m1", "1", move |pipe| {
            gateway(pipe, dev, Arc::clone(&gateway_seen))
        })
        .await;
        let pins = tempfile::tempdir().expect("pins");
        let tickets = Arc::new(TicketPool::new(Some("ticket-0".into()), || {}));
        for index in 1..8 {
            tickets.supply(format!("ticket-{index}")).expect("ticket");
        }
        let dialer = Arc::new(TunnelDialer {
            params: StreamParams {
                machine_id: "m1".into(),
                session_id: DIRECT_ATTACH_SESSION_ID.into(),
                enrollment_epoch: "1".into(),
                pinned_machine_attach_public_key: machine.public_key.clone(),
                relay_origin: None,
                direct_ws_url: Some(format!("ws://{machine_addr}")),
            },
            identity: device,
            target: dev,
            tickets: Arc::clone(&tickets),
            pin_dir: pins.path().to_path_buf(),
            on_v6: Arc::default(),
        });
        let registry = Arc::new(PreviewRegistry::default());
        let started = registry
            .start(
                "site-1".into(),
                dev,
                dialer,
                Some(tickets),
                PreviewConfig::default(),
            )
            .await
            .expect("start");
        let port = started.port;
        let host = format!("127.0.0.1:{port}");
        assert_eq!(started.host, host);
        let token = started
            .url
            .split_once("#t=")
            .expect("token fragment")
            .1
            .to_owned();
        assert!(started
            .url
            .starts_with(&format!("http://{host}{ENTER_PATH}#t=")));

        let get = |path: &str, host: &str, cookie: Option<&str>| {
            let cookie = cookie
                .map(|value| format!("Cookie: {value}\r\n"))
                .unwrap_or_default();
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{cookie}Connection: close\r\n\r\n")
        };
        assert_eq!(status(&raw(port, get("/app.js", &host, None)).await), 401);
        assert_eq!(
            status(&raw(port, get("/app.js", "evil.test", None)).await),
            403
        );
        assert_eq!(
            status(&raw(port, get("/app.js", "localhost", None)).await),
            403
        );
        let guess = format!("{AUTH_COOKIE_PREFIX}{port}=guess");
        assert_eq!(
            status(&raw(port, get("/app.js", &host, Some(&guess))).await),
            401
        );

        let enter_page = raw(port, get(ENTER_PATH, &host, None)).await;
        assert_eq!(status(&enter_page), 200);
        assert!(enter_page.contains("history.replaceState"));
        assert_eq!(
            status(&raw(port, get(ENTER_PATH, "evil.test", None)).await),
            403
        );

        let post = |token: &str, origin: Option<&str>| {
            let origin = origin
                .map(|value| format!("Origin: {value}\r\n"))
                .unwrap_or_default();
            format!(
                "POST {ENTER_PATH} HTTP/1.1\r\nHost: {host}\r\n{origin}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token}",
                token.len()
            )
        };
        let local_origin = format!("http://{host}");
        assert_eq!(status(&raw(port, post(&token, None)).await), 403);
        assert_eq!(
            status(&raw(port, post(&token, Some("http://evil.test"))).await),
            403
        );
        assert_eq!(
            status(&raw(port, post("wrong-token", Some(&local_origin))).await),
            401
        );
        let entered = raw(port, post(&token, Some(&local_origin))).await;
        assert_eq!(status(&entered), 204);
        let set_cookie = header_value(&entered, "set-cookie").expect("set-cookie");
        assert!(
            set_cookie.ends_with("; HttpOnly; SameSite=Strict; Path=/"),
            "{set_cookie}"
        );
        let cookie = set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .to_owned();
        let value = cookie
            .strip_prefix(&format!("{AUTH_COOKIE_PREFIX}{port}="))
            .expect("port-scoped name");
        let sibling = format!("{AUTH_COOKIE_PREFIX}{}={value}", port.wrapping_add(1));
        assert_eq!(
            status(&raw(port, get("/app.js", &host, Some(&sibling))).await),
            401
        );

        let asset = raw(
            port,
            get("/app.js", &host, Some(&format!("{cookie}; theme=dark"))),
        )
        .await;
        assert_eq!(status(&asset), 200, "{asset}");
        assert!(asset.contains(&format!(
            "export const hmr = 1; // host=127.0.0.1:{} cookie=theme=dark",
            dev.port()
        )));
        assert_eq!(header_value(&asset, "cache-control"), Some("no-store"));
        assert_eq!(
            header_value(&asset, "content-security-policy"),
            Some(
                format!("connect-src 'self' http://127.0.0.1:{port} ws://127.0.0.1:{port}")
                    .as_str()
            )
        );
        assert_eq!(header_value(&asset, "access-control-allow-origin"), None);
        assert_eq!(header_value(&asset, "service-worker-allowed"), None);

        let oversized = format!(
            "POST /upload HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        assert_eq!(status(&raw(port, oversized).await), 413);

        let mut hmr_request = format!("ws://{host}/hmr")
            .into_client_request()
            .expect("ws request");
        hmr_request
            .headers_mut()
            .insert("cookie", HeaderValue::from_str(&cookie).expect("cookie"));
        let tcp = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let (mut hmr, response) = tokio_tungstenite::client_async(hmr_request, tcp)
            .await
            .expect("hmr upgrade");
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        hmr.send(Message::text("{\"type\":\"ping\"}"))
            .await
            .expect("send");
        let echoed = hmr.next().await.expect("echo").expect("frame");
        assert_eq!(echoed, Message::text("{\"type\":\"ping\"}"));

        let anonymous = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        assert!(
            tokio_tungstenite::client_async(format!("ws://{host}/hmr"), anonymous)
                .await
                .is_err()
        );

        let forwarded = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert!(!forwarded.is_empty());
        assert!(
            forwarded
                .iter()
                .all(|uri| uri.contains("preview=true&host=127.0.0.1")),
            "{forwarded:?}"
        );
        assert_eq!(registry.list().len(), 1);

        registry.stop_all().await;
        assert!(registry.list().is_empty());
        assert!(
            TcpStream::connect(("127.0.0.1", port)).await.is_err(),
            "the port is released"
        );
        assert!(hmr
            .next()
            .await
            .is_none_or(|frame| frame.is_err() || matches!(frame, Ok(Message::Close(_)))));
    }

    /// The gateway as the machine has it: it connects first, and answers 502 when that fails.
    async fn connecting_gateway(mut pipe: DuplexStream, asked: Arc<Mutex<Vec<SocketAddr>>>) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let Ok(byte) = pipe.read_u8().await else {
                return;
            };
            head.push(byte);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let field = |name: &str| {
            let (_, rest) = head.split_once(name).expect("field");
            rest.split(['&', ' ']).next().expect("value").to_owned()
        };
        let target = SocketAddr::new(
            field("&host=").parse().expect("literal"),
            field("&port=").parse().expect("port"),
        );
        asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(target);
        let Ok(mut tcp) = TcpStream::connect(target).await else {
            let _ = pipe
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        };
        let key = header_value(&head, "sec-websocket-key")
            .expect("key")
            .to_owned();
        let accept = derive_accept_key(key.as_bytes());
        let reply = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
        pipe.write_all(reply.as_bytes()).await.expect("accept");
        let socket =
            tokio_tungstenite::WebSocketStream::from_raw_socket(pipe, Role::Server, None).await;
        let mut socket = WebSocketByteStream::new(socket);
        let _ = tokio::io::copy_bidirectional(&mut socket, &mut tcp).await;
    }

    /// Starts a preview of a port; returns the local port and a cookie that lets requests in.
    async fn preview_of(
        port: u16,
        asked: Arc<Mutex<Vec<SocketAddr>>>,
        pins: &Path,
    ) -> (Arc<PreviewRegistry>, u16, String) {
        let machine = generate_attach_identity();
        let machine_addr = test_machine::spawn(machine.clone(), "m1", "1", move |pipe| {
            connecting_gateway(pipe, Arc::clone(&asked))
        })
        .await;
        let tickets = Arc::new(TicketPool::new(Some("ticket-0".into()), || {}));
        for index in 1..8 {
            tickets.supply(format!("ticket-{index}")).expect("ticket");
        }
        let target = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
        let dialer = Arc::new(TunnelDialer {
            params: StreamParams {
                machine_id: "m1".into(),
                session_id: DIRECT_ATTACH_SESSION_ID.into(),
                enrollment_epoch: "1".into(),
                pinned_machine_attach_public_key: machine.public_key.clone(),
                relay_origin: None,
                direct_ws_url: Some(format!("ws://{machine_addr}")),
            },
            identity: generate_attach_identity(),
            target,
            tickets: Arc::clone(&tickets),
            pin_dir: pins.to_path_buf(),
            on_v6: Arc::default(),
        });
        let registry = Arc::new(PreviewRegistry::default());
        let started = registry
            .start(
                "site-1".into(),
                target,
                dialer,
                Some(tickets),
                PreviewConfig::default(),
            )
            .await
            .expect("start");
        let token = started.url.split_once("#t=").expect("token").1.to_owned();
        let host = format!("127.0.0.1:{}", started.port);
        let length = token.len();
        let entered = raw(started.port, format!("POST {ENTER_PATH} HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{token}")).await;
        let cookie = header_value(&entered, "set-cookie").expect("cookie");
        let cookie = cookie.split(';').next().expect("pair").to_owned();
        (registry, started.port, cookie)
    }

    fn ask(port: u16, cookie: &str, accept: &str) -> String {
        format!("GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: {accept}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n")
    }

    #[tokio::test]
    async fn a_server_that_listens_on_the_v6_loopback_only_is_reached_and_remembered() {
        let listener = TcpListener::bind(("::1", 0)).await.expect("bind v6");
        let dev = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                read_head(&mut tcp).await;
                let _ = tcp
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nv6")
                    .await;
            }
        });
        let asked = Arc::new(Mutex::new(Vec::new()));
        let pins = tempfile::tempdir().expect("pins");
        let (_registry, port, cookie) =
            preview_of(dev.port(), Arc::clone(&asked), pins.path()).await;
        for _ in 0..2 {
            let answer = raw(port, ask(port, &cookie, "*/*")).await;
            assert_eq!(status(&answer), 200, "{answer}");
            assert!(answer.ends_with("v6"), "{answer}");
        }
        let v4 = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), dev.port());
        assert_eq!(
            *asked.lock().unwrap_or_else(PoisonError::into_inner),
            [v4, dev, dev]
        );
    }

    #[tokio::test]
    async fn a_port_that_nothing_listens_on_answers_with_a_page_for_a_person() {
        let free = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let silent = free.local_addr().expect("addr").port();
        drop(free);
        let pins = tempfile::tempdir().expect("pins");
        let (_registry, port, cookie) = preview_of(silent, Arc::default(), pins.path()).await;
        let page = raw(port, ask(port, &cookie, "text/html,*/*;q=0.8")).await;
        assert_eq!(status(&page), 502, "{page}");
        assert_eq!(
            header_value(&page, "content-type"),
            Some("text/html; charset=utf-8")
        );
        assert!(page.contains("location.reload()"), "{page}");
        let script = raw(port, ask(port, &cookie, "*/*")).await;
        assert_eq!(status(&script), 502);
        assert!(script.ends_with("PREVIEW_NOT_LISTENING"), "{script}");
    }

    #[tokio::test]
    async fn connections_over_the_cap_are_refused() {
        let registry = Arc::new(PreviewRegistry::default());
        let config = PreviewConfig {
            max_conns: 1,
            ..PreviewConfig::default()
        };
        let target = validate_preview_target("127.0.0.1", 5173).expect("target");
        let started = registry
            .start(
                "site-cap".into(),
                target,
                Arc::new(NeverDialer),
                None,
                config,
            )
            .await
            .expect("start");
        let port = started.port;
        let mut held = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("first");
        held.write_all(
            format!("GET {ENTER_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
        )
        .await
        .expect("write");
        let mut first = [0u8; 12];
        held.read_exact(&mut first).await.expect("first answer");
        assert_eq!(&first, b"HTTP/1.1 200");
        let refused = raw(
            port,
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        )
        .await;
        assert_eq!(status(&refused), 503, "{refused}");
        assert!(registry.stop("site-cap").await);
        assert!(!registry.stop("site-cap").await);
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn a_waiting_connection_wakes_when_a_ticket_is_supplied() {
        let requested = Arc::new(Notify::new());
        let signal = Arc::clone(&requested);
        let pool = Arc::new(TicketPool::new(None, move || signal.notify_one()));
        let waiter = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move { pool.take().await }
        });
        requested.notified().await;
        assert_eq!(
            pool.supply("bad ticket".into()),
            Err(PreviewError::InvalidRequest)
        );
        pool.supply("fresh-1".into()).expect("supply");
        assert_eq!(waiter.await.expect("join"), Ok("fresh-1".to_owned()));

        let registry = Arc::new(PreviewRegistry::default());
        assert_eq!(
            registry.supply_ticket("missing", "t-1".into()),
            Err(PreviewError::NotFound)
        );
    }
}
