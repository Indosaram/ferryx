//! Desktop loopback-only ephemeral port forwarder for Noise-IK paired hosts.
//!
//! Binds strictly on `127.0.0.1:0` (never a wildcard address) and tunnels each accepted local
//! TCP connection over the authenticated paired-host TCP forward channel (`tcp_forward_v1`) to
//! `127.0.0.1:<port>` or `[::1]:<port>` on the remote paired machine.
//!
//! Also hosts the authoritative Rust loopback URL classifier (`parse_remote_loopback_url`) and
//! target guard (`validate_remote_loopback_target`) shared with desktop IPC so both SSH and
//! paired-host one-click localhost link forwards enforce identical SSRF protections.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

/// Maximum concurrent TCP connections accepted by a single ephemeral forward.
pub const DEFAULT_MAX_CONNS: usize = 64;
/// Default idle timeout after which an unused ephemeral forward auto-reaps.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
/// Default timeout for opening one upstream paired-host TCP tunnel stream.
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_CHECK_MAX: Duration = Duration::from_secs(30);
const ACCEPT_RETRY_BASE_MS: u64 = 10;

/// Supported URL schemes for remote loopback port forwarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopbackScheme {
    Http,
    Https,
}

impl LoopbackScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

/// Strictly validated remote loopback URL accepted for one-click local port forwarding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedRemoteLoopbackUrl {
    pub scheme: LoopbackScheme,
    /// Normalized host representation: `"localhost"`, `"127.0.0.1"`, or `"[::1]"`.
    pub host: String,
    /// Canonical IP literal to dial on the remote machine (`"127.0.0.1"` or `"::1"`).
    pub remote_host_ip: String,
    /// Explicit valid TCP port (`1..=65535`).
    pub port: u16,
    /// Preserved path + optional `?query` + optional `#fragment`.
    pub path_and_query: String,
    /// Trimmed original URL string.
    pub original_url: String,
}

/// Structured errors returned by the loopback URL validator and desktop paired-host forwarder.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LocalhostForwardError {
    #[error("{0}")]
    InvalidUrl(String),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    TargetNotLoopback(String),
    #[error("Failed to bind local loopback listener on 127.0.0.1: {0}")]
    BindFailed(String),
    #[error("Paired host unavailable ({code}): {message}")]
    Upstream { code: String, message: String },
    #[error("Timed out connecting to paired host loopback target")]
    Timeout,
}

impl LocalhostForwardError {
    pub fn code(&self) -> &str {
        match self {
            Self::InvalidUrl(_) => "INVALID_LOOPBACK_URL",
            Self::InvalidRequest(_) => "INVALID_REQUEST",
            Self::TargetNotLoopback(_) => "TARGET_NOT_LOOPBACK",
            Self::BindFailed(_) => "LOCAL_BIND_FAILED",
            Self::Upstream { code, .. } => code.as_str(),
            Self::Timeout => "TIMEOUT",
        }
    }
}

/// Parses and validates a remote loopback URL strictly.
///
/// Accepts ONLY `http://` or `https://` URLs whose authority is literally:
/// - `localhost:<port>`
/// - `127.0.0.1:<port>`
/// - `[::1]:<port>`
///
/// with an explicit decimal port in `1..=65535` (no leading zeros). Strictly rejects:
/// - non-HTTP(S) schemes (`ws:`, `wss:`, `file:`, `ftp:`, `javascript:`, `data:`, etc.)
/// - missing explicit ports (`http://localhost`, `https://127.0.0.1/app`)
/// - userinfo / `@` tricks (`http://127.0.0.1@evil.com:3000`, `http://user@localhost:3000`)
/// - subdomain / suffix spoofing (`http://localhost.evil.com:3000`, `http://sub.localhost:3000`,
///   `http://localhost.:3000`)
/// - alternative IP encodings (`127.1`, `127.0.0.2`, `0177.0.0.1`, `0x7f000001`, `2130706433`,
///   `0.0.0.0`, `[::ffff:127.0.0.1]`, `[0:0:0:0:0:0:0:1]`)
/// - backslash authority confusion (`http://127.0.0.1\@evil.com:80`)
/// - control characters or embedded whitespace.
pub fn parse_remote_loopback_url(
    raw: &str,
) -> Result<ParsedRemoteLoopbackUrl, LocalhostForwardError> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(LocalhostForwardError::InvalidUrl(
            "URL must not contain control characters".into(),
        ));
    }
    let trimmed = raw.trim_matches(' ');
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(LocalhostForwardError::InvalidUrl(
            "URL must be non-empty without internal whitespace".into(),
        ));
    }

    let (scheme, rest) = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        (LoopbackScheme::Http, &trimmed[7..])
    } else if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        (LoopbackScheme::Https, &trimmed[8..])
    } else {
        return Err(LocalhostForwardError::InvalidUrl(
            "Only http:// and https:// URLs are supported for port forwarding".into(),
        ));
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(LocalhostForwardError::InvalidUrl(
            "URL is missing a loopback host and port".into(),
        ));
    }
    if authority.contains('\\') {
        return Err(LocalhostForwardError::InvalidUrl(
            "Backslashes are not permitted in URL authority".into(),
        ));
    }
    if authority.contains('@') {
        return Err(LocalhostForwardError::InvalidUrl(
            "Userinfo credentials are not permitted in forwarded loopback URLs".into(),
        ));
    }

    let (normalized_host, remote_host_ip, port_str) = if authority.starts_with('[') {
        let Some((bracketed_host, port_part)) = authority.rsplit_once(':') else {
            return Err(LocalhostForwardError::InvalidUrl(
                "IPv6 loopback URL must include an explicit port".into(),
            ));
        };
        if !bracketed_host.eq_ignore_ascii_case("[::1]") {
            return Err(LocalhostForwardError::TargetNotLoopback(
                "Only localhost, 127.0.0.1, or [::1] targets may be forwarded".into(),
            ));
        }
        ("[::1]", "::1", port_part)
    } else {
        let Some((raw_host, port_part)) = authority.split_once(':') else {
            return Err(LocalhostForwardError::InvalidUrl(
                "Loopback URL must specify an explicit port".into(),
            ));
        };
        if port_part.contains(':') {
            return Err(LocalhostForwardError::InvalidUrl(
                "Invalid host:port authority".into(),
            ));
        }
        if raw_host.eq_ignore_ascii_case("localhost") {
            ("localhost", "127.0.0.1", port_part)
        } else if raw_host == "127.0.0.1" {
            ("127.0.0.1", "127.0.0.1", port_part)
        } else {
            return Err(LocalhostForwardError::TargetNotLoopback(
                "Only localhost, 127.0.0.1, or [::1] targets may be forwarded".into(),
            ));
        }
    };

    if port_str.is_empty()
        || port_str.starts_with('0')
        || !port_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(LocalhostForwardError::InvalidUrl(
            "Loopback URL port must be an explicit integer between 1 and 65535".into(),
        ));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        LocalhostForwardError::InvalidUrl(
            "Loopback URL port must be an explicit integer between 1 and 65535".into(),
        )
    })?;
    if port == 0 {
        return Err(LocalhostForwardError::InvalidUrl(
            "Loopback URL port must be between 1 and 65535".into(),
        ));
    }

    // Second defense-in-depth pass with the standard WHATWG-compatible `url` parser.
    let parsed = Url::parse(trimmed)
        .map_err(|_| LocalhostForwardError::InvalidUrl("Malformed loopback URL".into()))?;
    if parsed.scheme() != scheme.as_str() {
        return Err(LocalhostForwardError::InvalidUrl(
            "URL scheme mismatch".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(LocalhostForwardError::InvalidUrl(
            "Userinfo credentials are not permitted in forwarded loopback URLs".into(),
        ));
    }
    if parsed.host_str() != Some(normalized_host) {
        return Err(LocalhostForwardError::TargetNotLoopback(
            "Parsed URL host did not match canonical loopback host".into(),
        ));
    }
    if parsed.port_or_known_default() != Some(port) {
        return Err(LocalhostForwardError::InvalidUrl(
            "Parsed URL port did not match explicit port".into(),
        ));
    }

    let mut path_and_query = if parsed.path().is_empty() {
        "/".to_owned()
    } else {
        parsed.path().to_owned()
    };
    if let Some(query) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        path_and_query.push('#');
        path_and_query.push_str(fragment);
    }

    Ok(ParsedRemoteLoopbackUrl {
        scheme,
        host: normalized_host.to_owned(),
        remote_host_ip: remote_host_ip.to_owned(),
        port,
        path_and_query,
        original_url: trimmed.to_owned(),
    })
}

/// Validates a target `(host, port)` pair for remote loopback forwarding.
///
/// Accepts `None` (defaults to `127.0.0.1`), `"localhost"` (case-insensitive, normalized to
/// `127.0.0.1`), `"127.0.0.1"`, `"::1"`, or `"[::1]"` with a port in `1..=65535`.
pub fn validate_remote_loopback_target(
    host: Option<&str>,
    port: u16,
) -> Result<SocketAddr, LocalhostForwardError> {
    if port == 0 {
        return Err(LocalhostForwardError::TargetNotLoopback(
            "Target port must be between 1 and 65535".into(),
        ));
    }
    let ip = match host.map(str::trim) {
        None | Some("127.0.0.1") => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some(raw) if raw.eq_ignore_ascii_case("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some("::1") | Some("[::1]") => IpAddr::V6(Ipv6Addr::LOCALHOST),
        Some(_) => {
            return Err(LocalhostForwardError::TargetNotLoopback(
                "Only localhost, 127.0.0.1, or ::1 targets may be forwarded".into(),
            ));
        }
    };
    Ok(SocketAddr::new(ip, port))
}

/// Rewrites a validated remote loopback URL to point at the local ephemeral loopback listener.
pub fn rewrite_loopback_url(
    parsed: &ParsedRemoteLoopbackUrl,
    local_port: u16,
) -> Result<String, LocalhostForwardError> {
    if local_port == 0 {
        return Err(LocalhostForwardError::InvalidRequest(
            "Local forward port must be between 1 and 65535".into(),
        ));
    }
    let path = if parsed.path_and_query.is_empty() {
        "/"
    } else {
        parsed.path_and_query.as_str()
    };
    Ok(format!(
        "{}://127.0.0.1:{local_port}{path}",
        parsed.scheme.as_str()
    ))
}

/// Bidirectional byte stream carried over an authenticated paired-host channel.
pub trait ForwardStream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> ForwardStream for T {}

pub type DialFuture =
    Pin<Box<dyn Future<Output = Result<Box<dyn ForwardStream>, LocalhostForwardError>> + Send>>;

pub type PreflightFuture = Pin<Box<dyn Future<Output = Result<(), LocalhostForwardError>> + Send>>;

/// Abstraction over the authenticated Noise-IK paired-host TCP forward transport.
///
/// Desktop production code implements this via `DaemonClient` (`PairedTcpForwardAttach`),
/// which rides the daemon's authenticated Noise-IK direct/relay channel to the remote
/// gateway's `/api/v1/tunnel/tcp` endpoint. Tests inject an in-process loopback dialer.
pub trait PairedTcpDialer: Send + Sync + 'static {
    /// Verifies host availability and `tcp_forward_v1` capability before publishing a local port.
    fn preflight(&self, _host_id: &str, _target: SocketAddr) -> PreflightFuture {
        Box::pin(async { Ok(()) })
    }

    /// Opens one authenticated byte stream to `target` on `host_id`.
    fn dial(&self, host_id: String, target: SocketAddr) -> DialFuture;
}

/// Tunable bounds for [`DesktopLocalhostForwardRegistry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopForwardConfig {
    pub max_conns: usize,
    pub idle_ttl: Duration,
    pub dial_timeout: Duration,
}

impl Default for DesktopForwardConfig {
    fn default() -> Self {
        Self {
            max_conns: DEFAULT_MAX_CONNS,
            idle_ttl: DEFAULT_IDLE_TTL,
            dial_timeout: DEFAULT_DIAL_TIMEOUT,
        }
    }
}

/// Snapshot of an active desktop paired-host loopback forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLocalhostForwardView {
    pub forward_id: String,
    pub host_id: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_host: String,
    pub local_port: u16,
    pub active_conns: usize,
    pub owner_session_ids: Vec<String>,
    pub created_at_ms: u64,
    pub last_active_ms: u64,
    pub reused: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn listener_closed(listener: &TcpListener, error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::InvalidInput || listener.local_addr().is_err()
}

struct ForwardRuntime {
    forward_id: String,
    host_id: String,
    target: SocketAddr,
    local_port: u16,
    config: DesktopForwardConfig,
    created_at_ms: u64,
    last_active_ms: AtomicU64,
    active_conns: AtomicUsize,
    owner_sessions: Mutex<HashSet<String>>,
    dialer: Arc<dyn PairedTcpDialer>,
    shutdown: Notify,
}

impl ForwardRuntime {
    fn touch(&self) {
        self.last_active_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn is_idle(&self, now: u64) -> bool {
        let ttl_ms = u64::try_from(self.config.idle_ttl.as_millis()).unwrap_or(u64::MAX);
        ttl_ms > 0
            && self.active_conns.load(Ordering::Acquire) == 0
            && now.saturating_sub(self.last_active_ms.load(Ordering::Relaxed)) >= ttl_ms
    }

    fn view(&self, reused: bool) -> DesktopLocalhostForwardView {
        let mut owner_session_ids: Vec<String> =
            self.owner_sessions.lock().iter().cloned().collect();
        owner_session_ids.sort();
        DesktopLocalhostForwardView {
            forward_id: self.forward_id.clone(),
            host_id: self.host_id.clone(),
            remote_host: self.target.ip().to_string(),
            remote_port: self.target.port(),
            local_host: Ipv4Addr::LOCALHOST.to_string(),
            local_port: self.local_port,
            active_conns: self.active_conns.load(Ordering::Acquire),
            owner_session_ids,
            created_at_ms: self.created_at_ms,
            last_active_ms: self.last_active_ms.load(Ordering::Relaxed),
            reused,
        }
    }
}

struct ConnectionPermit(Arc<ForwardRuntime>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

struct ForwardEntry {
    runtime: Arc<ForwardRuntime>,
    task: JoinHandle<()>,
}

/// Manages ephemeral `127.0.0.1:0` loopback forwards for Noise-IK paired hosts.
///
/// Forwards are deduplicated per `(host_id, remote_port)` and track owning terminal session IDs
/// so they auto-reap when the owning session closes, the paired host disconnects/is forgotten,
/// or the forward stays idle past `config.idle_ttl`.
pub struct DesktopLocalhostForwardRegistry {
    dialer: Arc<dyn PairedTcpDialer>,
    config: DesktopForwardConfig,
    entries: Mutex<HashMap<String, ForwardEntry>>,
}

impl DesktopLocalhostForwardRegistry {
    pub fn new(dialer: Arc<dyn PairedTcpDialer>, config: DesktopForwardConfig) -> Arc<Self> {
        Arc::new(Self {
            dialer,
            config,
            entries: Mutex::new(HashMap::new()),
        })
    }

    /// Opens (or deduplicates) an ephemeral loopback forward on `127.0.0.1:0` for
    /// `(host_id, remote_host, remote_port)` owned by `owner_session_id`.
    pub async fn open(
        self: &Arc<Self>,
        host_id: String,
        remote_host: Option<&str>,
        remote_port: u16,
        owner_session_id: String,
    ) -> Result<DesktopLocalhostForwardView, LocalhostForwardError> {
        let host_id = host_id.trim().to_owned();
        if host_id.is_empty() {
            return Err(LocalhostForwardError::InvalidRequest(
                "hostId must be non-empty".into(),
            ));
        }
        let owner_session_id = owner_session_id.trim().to_owned();
        if owner_session_id.is_empty() {
            return Err(LocalhostForwardError::InvalidRequest(
                "sessionId must be non-empty".into(),
            ));
        }
        let target = validate_remote_loopback_target(remote_host, remote_port)?;

        // Fast path: reuse an active forward for the same (host_id, remote_port).
        if let Some(existing) = self.find_and_attach(&host_id, remote_port, &owner_session_id) {
            return Ok(existing);
        }

        // Preflight paired host authorization & tcp_forward_v1 capability before binding.
        self.dialer.preflight(&host_id, target).await?;

        // Strictly bind loopback IPv4 with kernel-assigned ephemeral port (never 0.0.0.0).
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|err| LocalhostForwardError::BindFailed(err.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| LocalhostForwardError::BindFailed(err.to_string()))?;
        if local_addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) || local_addr.port() == 0 {
            return Err(LocalhostForwardError::BindFailed(
                "Listener did not bind to a 127.0.0.1 ephemeral port".into(),
            ));
        }
        let local_port = local_addr.port();

        let forward_id = format!("paired:{}", uuid::Uuid::new_v4());
        let now = now_ms();
        let mut owners = HashSet::new();
        owners.insert(owner_session_id.clone());

        let runtime = Arc::new(ForwardRuntime {
            forward_id: forward_id.clone(),
            host_id: host_id.clone(),
            target,
            local_port,
            config: self.config,
            created_at_ms: now,
            last_active_ms: AtomicU64::new(now),
            active_conns: AtomicUsize::new(0),
            owner_sessions: Mutex::new(owners),
            dialer: Arc::clone(&self.dialer),
            shutdown: Notify::new(),
        });

        let mut guard = self.entries.lock();
        // Re-check deduplication after awaiting preflight + bind so concurrent opens collapse
        // cleanly into a single listener per (host_id, remote_port).
        if let Some(winner) =
            Self::find_and_attach_locked(&mut guard, &host_id, remote_port, &owner_session_id)
        {
            drop(listener);
            return Ok(winner);
        }

        let task = tokio::spawn(serve_forward(
            listener,
            Arc::clone(&runtime),
            Arc::downgrade(self),
        ));
        let view = runtime.view(false);
        guard.insert(forward_id, ForwardEntry { runtime, task });
        Ok(view)
    }

    fn find_and_attach(
        &self,
        host_id: &str,
        remote_port: u16,
        owner_session_id: &str,
    ) -> Option<DesktopLocalhostForwardView> {
        let mut guard = self.entries.lock();
        Self::find_and_attach_locked(&mut guard, host_id, remote_port, owner_session_id)
    }

    fn find_and_attach_locked(
        entries: &mut HashMap<String, ForwardEntry>,
        host_id: &str,
        remote_port: u16,
        owner_session_id: &str,
    ) -> Option<DesktopLocalhostForwardView> {
        // Prune finished tasks before deduplicating.
        entries.retain(|_, entry| !entry.task.is_finished());
        let entry = entries.values().find(|entry| {
            entry.runtime.host_id == host_id && entry.runtime.target.port() == remote_port
        })?;
        entry
            .runtime
            .owner_sessions
            .lock()
            .insert(owner_session_id.to_owned());
        entry.runtime.touch();
        Some(entry.runtime.view(true))
    }

    fn forget(&self, forward_id: &str) {
        self.entries.lock().remove(forward_id);
    }

    /// Lists active paired-host loopback forwards, optionally filtered by `host_id` and/or
    /// `session_id`.
    pub fn list(
        &self,
        host_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Vec<DesktopLocalhostForwardView> {
        let mut guard = self.entries.lock();
        guard.retain(|_, entry| !entry.task.is_finished());
        let mut views: Vec<DesktopLocalhostForwardView> = guard
            .values()
            .filter(|entry| host_id.is_none_or(|h| entry.runtime.host_id == h))
            .filter(|entry| {
                session_id.is_none_or(|s| entry.runtime.owner_sessions.lock().contains(s))
            })
            .map(|entry| entry.runtime.view(false))
            .collect();
        views.sort_by(|a, b| {
            (&a.host_id, a.remote_port, &a.forward_id).cmp(&(
                &b.host_id,
                b.remote_port,
                &b.forward_id,
            ))
        });
        views
    }

    /// Stops one forward by ID. Returns `true` if a live forward was stopped.
    pub async fn stop(&self, forward_id: &str) -> bool {
        let entry = self.entries.lock().remove(forward_id);
        match entry {
            Some(entry) => {
                stop_entry(entry).await;
                true
            }
            None => false,
        }
    }

    /// Releases `session_id` from every forward it owns and stops any forward that has no
    /// remaining owning sessions. Returns the stopped `forward_id`s.
    pub async fn reap_session(&self, session_id: &str) -> Vec<String> {
        let to_stop: Vec<(String, ForwardEntry)> = {
            let mut guard = self.entries.lock();
            let mut doomed = Vec::new();
            for (id, entry) in guard.iter() {
                let mut owners = entry.runtime.owner_sessions.lock();
                if owners.remove(session_id) && owners.is_empty() {
                    doomed.push(id.clone());
                }
            }
            doomed
                .into_iter()
                .filter_map(|id| guard.remove(&id).map(|entry| (id, entry)))
                .collect()
        };
        let mut stopped = Vec::with_capacity(to_stop.len());
        for (id, entry) in to_stop {
            stop_entry(entry).await;
            stopped.push(id);
        }
        stopped.sort();
        stopped
    }

    /// Stops every forward targeting `host_id` (e.g., on host disconnect or forget).
    pub async fn reap_host(&self, host_id: &str) -> Vec<String> {
        let to_stop: Vec<(String, ForwardEntry)> = {
            let mut guard = self.entries.lock();
            let doomed: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| entry.runtime.host_id == host_id)
                .map(|(id, _)| id.clone())
                .collect();
            doomed
                .into_iter()
                .filter_map(|id| guard.remove(&id).map(|entry| (id, entry)))
                .collect()
        };
        let mut stopped = Vec::with_capacity(to_stop.len());
        for (id, entry) in to_stop {
            stop_entry(entry).await;
            stopped.push(id);
        }
        stopped.sort();
        stopped
    }

    /// Stops every active forward cleanly (e.g., on app shutdown).
    pub async fn stop_all(&self) {
        let entries: Vec<ForwardEntry> = {
            let mut guard = self.entries.lock();
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            stop_entry(entry).await;
        }
    }
}

impl Drop for DesktopLocalhostForwardRegistry {
    fn drop(&mut self) {
        let mut guard = self.entries.lock();
        for (_, entry) in guard.drain() {
            entry.runtime.shutdown.notify_waiters();
            entry.task.abort();
        }
    }
}

async fn stop_entry(entry: ForwardEntry) {
    entry.runtime.shutdown.notify_waiters();
    entry.task.abort();
    let _ = entry.task.await;
}

async fn serve_forward(
    listener: TcpListener,
    runtime: Arc<ForwardRuntime>,
    registry: Weak<DesktopLocalhostForwardRegistry>,
) {
    let mut connections = JoinSet::new();
    let idle_ms = u64::try_from(runtime.config.idle_ttl.as_millis()).unwrap_or(u64::MAX);
    let check_every = if idle_ms == 0 {
        IDLE_CHECK_MAX
    } else {
        Duration::from_millis((idle_ms / 4).max(1)).min(IDLE_CHECK_MAX)
    };
    let mut idle_tick = tokio::time::interval(check_every);
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut accept_failures: u32 = 0;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, _peer)) => {
                        accept_failures = 0;
                        if runtime.active_conns.load(Ordering::Acquire) >= runtime.config.max_conns {
                            drop(tcp);
                            continue;
                        }
                        let _ = tcp.set_nodelay(true);
                        runtime.active_conns.fetch_add(1, Ordering::AcqRel);
                        runtime.touch();
                        let permit = ConnectionPermit(Arc::clone(&runtime));
                        let rt = Arc::clone(&runtime);
                        connections.spawn(async move {
                            pump_connection(tcp, rt, permit).await;
                        });
                    }
                    Err(error) if listener_closed(&listener, &error) => {
                        tracing::warn!(
                            forward_id = %runtime.forward_id,
                            %error,
                            "paired desktop localhost forward listener closed"
                        );
                        break;
                    }
                    Err(error) => {
                        accept_failures = accept_failures.saturating_add(1);
                        if accept_failures == 1 || accept_failures.is_power_of_two() {
                            tracing::warn!(
                                forward_id = %runtime.forward_id,
                                %error,
                                accept_failures,
                                "paired desktop localhost forward accept failed; retrying"
                            );
                        }
                        tokio::time::sleep(Duration::from_millis(
                            ACCEPT_RETRY_BASE_MS << accept_failures.min(6),
                        ))
                        .await;
                    }
                }
            }
            _ = idle_tick.tick(), if idle_ms > 0 => {
                if runtime.is_idle(now_ms()) {
                    tracing::debug!(
                        forward_id = %runtime.forward_id,
                        host_id = %runtime.host_id,
                        remote_port = runtime.target.port(),
                        "auto-reaping idle paired desktop localhost forward"
                    );
                    break;
                }
            }
            _ = runtime.shutdown.notified() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    drop(listener);
    connections.shutdown().await;
    if let Some(registry) = registry.upgrade() {
        registry.forget(&runtime.forward_id);
    }
}

async fn pump_connection(
    mut local: TcpStream,
    runtime: Arc<ForwardRuntime>,
    _permit: ConnectionPermit,
) {
    let dial = runtime.dialer.dial(runtime.host_id.clone(), runtime.target);
    let upstream = match tokio::time::timeout(runtime.config.dial_timeout, dial).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            tracing::debug!(
                forward_id = %runtime.forward_id,
                host_id = %runtime.host_id,
                remote = %runtime.target,
                %error,
                "paired desktop localhost forward upstream dial failed"
            );
            return;
        }
        Err(_) => {
            tracing::debug!(
                forward_id = %runtime.forward_id,
                host_id = %runtime.host_id,
                remote = %runtime.target,
                "paired desktop localhost forward upstream dial timed out"
            );
            return;
        }
    };
    let mut upstream = upstream;
    let _ = tokio::io::copy_bidirectional(&mut local, &mut upstream).await;
    runtime.touch();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct LoopbackTestDialer {
        override_target: Mutex<Option<SocketAddr>>,
        preflight_calls: AtomicUsize,
        dial_calls: AtomicUsize,
        preflight_error: Mutex<Option<LocalhostForwardError>>,
    }

    impl LoopbackTestDialer {
        fn pointing_at(addr: SocketAddr) -> Arc<Self> {
            Arc::new(Self {
                override_target: Mutex::new(Some(addr)),
                preflight_calls: AtomicUsize::new(0),
                dial_calls: AtomicUsize::new(0),
                preflight_error: Mutex::new(None),
            })
        }

        fn failing_preflight(err: LocalhostForwardError) -> Arc<Self> {
            Arc::new(Self {
                override_target: Mutex::new(None),
                preflight_calls: AtomicUsize::new(0),
                dial_calls: AtomicUsize::new(0),
                preflight_error: Mutex::new(Some(err)),
            })
        }
    }

    impl PairedTcpDialer for LoopbackTestDialer {
        fn preflight(&self, _host_id: &str, _target: SocketAddr) -> PreflightFuture {
            self.preflight_calls.fetch_add(1, Ordering::SeqCst);
            let err = self.preflight_error.lock().clone();
            Box::pin(async move {
                match err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            })
        }

        fn dial(&self, _host_id: String, target: SocketAddr) -> DialFuture {
            self.dial_calls.fetch_add(1, Ordering::SeqCst);
            let actual = self.override_target.lock().unwrap_or(target);
            Box::pin(async move {
                let stream = TcpStream::connect(actual).await.map_err(|e| {
                    LocalhostForwardError::Upstream {
                        code: "HOST_UNAVAILABLE".into(),
                        message: e.to_string(),
                    }
                })?;
                Ok(Box::new(stream) as Box<dyn ForwardStream>)
            })
        }
    }

    #[test]
    fn parse_remote_loopback_url_accepts_strict_loopback_urls_with_explicit_port() {
        let cases = [
            (
                "http://localhost:3000",
                LoopbackScheme::Http,
                "localhost",
                "127.0.0.1",
                3000,
                "/",
            ),
            (
                "HTTP://LOCALHOST:80/api/health?verbose=1#top",
                LoopbackScheme::Http,
                "localhost",
                "127.0.0.1",
                80,
                "/api/health?verbose=1#top",
            ),
            (
                "https://127.0.0.1:443/dashboard",
                LoopbackScheme::Https,
                "127.0.0.1",
                "127.0.0.1",
                443,
                "/dashboard",
            ),
            (
                "http://127.0.0.1:5173/vite?v=2",
                LoopbackScheme::Http,
                "127.0.0.1",
                "127.0.0.1",
                5173,
                "/vite?v=2",
            ),
            (
                "https://[::1]:8443/secure?a=b#frag",
                LoopbackScheme::Https,
                "[::1]",
                "::1",
                8443,
                "/secure?a=b#frag",
            ),
            (
                "  http://localhost:65535/  ",
                LoopbackScheme::Http,
                "localhost",
                "127.0.0.1",
                65535,
                "/",
            ),
            (
                "http://127.0.0.1:1/min",
                LoopbackScheme::Http,
                "127.0.0.1",
                "127.0.0.1",
                1,
                "/min",
            ),
        ];

        for (raw, scheme, host, ip, port, path) in cases {
            let parsed = parse_remote_loopback_url(raw).expect(raw);
            assert_eq!(parsed.scheme, scheme, "{raw}");
            assert_eq!(parsed.host, host, "{raw}");
            assert_eq!(parsed.remote_host_ip, ip, "{raw}");
            assert_eq!(parsed.port, port, "{raw}");
            assert_eq!(parsed.path_and_query, path, "{raw}");
        }
    }

    #[test]
    fn parse_remote_loopback_url_rejects_ssrf_and_invalid_inputs() {
        let rejected = [
            "",
            "   ",
            "http://localhost",
            "https://localhost/app",
            "http://127.0.0.1",
            "http://[::1]",
            "http://localhost:0",
            "http://localhost:65536",
            "http://localhost:080",
            "http://localhost:-1",
            "http://localhost:abc",
            "http://localhost:",
            "http://localhost.evil.com:3000",
            "http://sub.localhost:3000",
            "http://localhost.:3000",
            "http://evil-localhost:3000",
            "http://127.0.0.1@evil.com:3000",
            "http://user@localhost:3000",
            "http://user:pass@127.0.0.1:3000",
            "http://@localhost:3000",
            "http://localhost:3000@evil.com/",
            "http://127.0.0.1\\@evil.com:3000",
            "http://evil.com\\@127.0.0.1:3000",
            "http://127.1:3000",
            "http://127.0.0.2:3000",
            "http://0177.0.0.1:3000",
            "http://0x7f000001:3000",
            "http://2130706433:3000",
            "http://0.0.0.0:3000",
            "http://169.254.169.254:80/latest/meta-data/",
            "http://10.0.0.1:3000",
            "http://example.com:3000",
            "http://[::ffff:127.0.0.1]:3000",
            "http://[0:0:0:0:0:0:0:1]:3000",
            "http://[127.0.0.1]:3000",
            "ws://localhost:3000",
            "wss://localhost:3000",
            "file:///etc/passwd",
            "ftp://localhost:21",
            "javascript:alert(1)",
            "data:text/html,hi",
            "http:/localhost:3000",
            "http:///localhost:3000",
            "http://localhost:3000\r\nEvil: 1",
            "http://localhost:3000/foo bar",
        ];

        for raw in rejected {
            assert!(
                parse_remote_loopback_url(raw).is_err(),
                "expected rejection for {raw:?}"
            );
        }
    }

    #[test]
    fn rewrite_loopback_url_preserves_scheme_and_path_on_loopback_ipv4() {
        let parsed = parse_remote_loopback_url("http://localhost:3000/api?x=1#s").unwrap();
        assert_eq!(
            rewrite_loopback_url(&parsed, 49152).unwrap(),
            "http://127.0.0.1:49152/api?x=1#s"
        );
        let parsed_https = parse_remote_loopback_url("https://[::1]:8443/app").unwrap();
        assert_eq!(
            rewrite_loopback_url(&parsed_https, 50001).unwrap(),
            "https://127.0.0.1:50001/app"
        );
        assert!(rewrite_loopback_url(&parsed, 0).is_err());
    }

    #[tokio::test]
    async fn forwards_http_and_tcp_over_paired_channel_on_loopback_only() {
        let backend = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let backend_addr = backend.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = backend.accept().await.unwrap();
            let mut req = [0u8; 256];
            let n = sock.read(&mut req).await.unwrap();
            assert!(std::str::from_utf8(&req[..n])
                .unwrap()
                .starts_with("GET /hello HTTP/1.1"));
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nworld")
                .await
                .unwrap();
        });

        let dialer = LoopbackTestDialer::pointing_at(backend_addr);
        let registry =
            DesktopLocalhostForwardRegistry::new(dialer.clone(), DesktopForwardConfig::default());

        let view = registry
            .open(
                "paired-host-1".into(),
                Some("localhost"),
                3000,
                "sess-1".into(),
            )
            .await
            .unwrap();
        assert_eq!(view.local_host, "127.0.0.1");
        assert!(view.local_port > 0);
        assert_eq!(view.remote_host, "127.0.0.1");
        assert_eq!(view.remote_port, 3000);
        assert!(!view.reused);
        assert_eq!(view.owner_session_ids, vec!["sess-1".to_string()]);
        assert_eq!(dialer.preflight_calls.load(Ordering::SeqCst), 1);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, view.local_port))
            .await
            .unwrap();
        client
            .write_all(b"GET /hello HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf).ends_with("world"));
        server.await.unwrap();

        assert!(registry.stop(&view.forward_id).await);
        assert!(!registry.stop(&view.forward_id).await);
        assert!(registry.list(None, None).is_empty());
        assert!(
            TcpStream::connect((Ipv4Addr::LOCALHOST, view.local_port))
                .await
                .is_err(),
            "stopped forward must close its local listener"
        );
    }

    #[tokio::test]
    async fn deduplicates_per_host_and_remote_port_and_reaps_by_session_and_host() {
        let backend = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let dialer = LoopbackTestDialer::pointing_at(backend.local_addr().unwrap());
        let registry =
            DesktopLocalhostForwardRegistry::new(dialer.clone(), DesktopForwardConfig::default());

        let first = registry
            .open("host-a".into(), Some("127.0.0.1"), 5173, "sess-1".into())
            .await
            .unwrap();
        let second = registry
            .open("host-a".into(), Some("localhost"), 5173, "sess-2".into())
            .await
            .unwrap();
        assert_eq!(first.forward_id, second.forward_id);
        assert_eq!(first.local_port, second.local_port);
        assert!(second.reused);
        assert_eq!(
            second.owner_session_ids,
            vec!["sess-1".to_string(), "sess-2".to_string()]
        );
        assert_eq!(dialer.preflight_calls.load(Ordering::SeqCst), 1);

        // Different port on same host gets a separate listener.
        let other_port = registry
            .open("host-a".into(), Some("127.0.0.1"), 8080, "sess-1".into())
            .await
            .unwrap();
        assert_ne!(other_port.forward_id, first.forward_id);
        assert_ne!(other_port.local_port, first.local_port);

        // Reaping sess-1 stops port 8080 (only owned by sess-1) but keeps 5173 (still owned by sess-2).
        let reaped_1 = registry.reap_session("sess-1").await;
        assert_eq!(reaped_1, vec![other_port.forward_id.clone()]);
        assert_eq!(registry.list(Some("host-a"), None).len(), 1);
        assert_eq!(
            registry.list(Some("host-a"), Some("sess-2"))[0].forward_id,
            first.forward_id
        );

        // Reaping sess-2 now stops port 5173 as well.
        let reaped_2 = registry.reap_session("sess-2").await;
        assert_eq!(reaped_2, vec![first.forward_id.clone()]);
        assert!(registry.list(None, None).is_empty());

        // Reaping by host stops all forwards for that host without touching another host.
        let h_a = registry
            .open("host-a".into(), None, 3000, "sess-3".into())
            .await
            .unwrap();
        let h_b = registry
            .open("host-b".into(), None, 3000, "sess-3".into())
            .await
            .unwrap();
        let reaped_host = registry.reap_host("host-a").await;
        assert_eq!(reaped_host, vec![h_a.forward_id]);
        let remaining = registry.list(None, None);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].forward_id, h_b.forward_id);

        registry.stop_all().await;
        assert!(registry.list(None, None).is_empty());
    }

    #[tokio::test]
    async fn idle_ttl_auto_reaps_unused_forward_and_preflight_failure_binds_nothing() {
        let failing = LoopbackTestDialer::failing_preflight(LocalhostForwardError::Upstream {
            code: "HOST_UNAVAILABLE".into(),
            message: "offline".into(),
        });
        let failing_reg =
            DesktopLocalhostForwardRegistry::new(failing, DesktopForwardConfig::default());
        let err = failing_reg
            .open("host-offline".into(), None, 3000, "sess-1".into())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "HOST_UNAVAILABLE");
        assert!(failing_reg.list(None, None).is_empty());

        let backend = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let dialer = LoopbackTestDialer::pointing_at(backend.local_addr().unwrap());
        let registry = DesktopLocalhostForwardRegistry::new(
            dialer,
            DesktopForwardConfig {
                max_conns: 4,
                idle_ttl: Duration::from_millis(60),
                dial_timeout: Duration::from_secs(2),
            },
        );
        let view = registry
            .open("host-idle".into(), Some("::1"), 4000, "sess-idle".into())
            .await
            .unwrap();
        assert_eq!(view.remote_host, "::1");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            registry.list(None, None).is_empty(),
            "idle forward must auto-reap after idle_ttl"
        );
    }
}
