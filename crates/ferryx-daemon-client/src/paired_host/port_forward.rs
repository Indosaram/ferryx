//! Local loopback TCP port-forward manager for paired hosts (`tcp_forward_v1`).
//!
//! Binds strictly on `127.0.0.1:<local_port>` and forwards each accepted local connection over
//! [`DaemonClient::attach_paired_tcp_forward`] to a canonical loopback target (`127.0.0.1` or
//! `::1`) on the paired host. Lives in `ferryx-daemon-client` behind [`TcpForwardConnector`] so
//! the cross-platform forwarding core is independently testable without compiling Tauri.

use std::collections::HashMap;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify, Semaphore};

use crate::daemon::client::{DaemonClient, DaemonLifecycle};
use crate::paired_host::client::{ClientError, Operation, OperationRequest};
use crate::scoped_contracts::Epoch;

/// Upper bound on concurrent local listening forwards managed by this app instance.
pub const MAX_ACTIVE_FORWARDS: usize = 16;

/// Upper bound on concurrent proxied TCP connections per active forward.
pub const MAX_CONNS_PER_FORWARD: usize = 64;

/// Click-created forwards close automatically after 30 minutes with zero active connections.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

/// Maximum wait for attaching one upstream paired-host TCP stream before aborting the connection.
pub const DEFAULT_ATTACH_TIMEOUT: Duration = Duration::from_secs(15);

/// Trait alias for a bidirectional async stream used by [`TcpForwardConnector`].
pub trait AsyncForwardStream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static
{
}

impl<T> AsyncForwardStream for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static
{
}

pub type BoxedForwardStream = Box<dyn AsyncForwardStream>;

/// Abstracts daemon pre-checks and per-connection stream attachment for unit testing.
pub trait TcpForwardConnector: Send + Sync + 'static {
    fn precheck<'a>(
        &'a self,
        host_id: String,
        generation: Epoch,
    ) -> Pin<Box<dyn Future<Output = Result<(), ClientError>> + Send + 'a>>;

    fn attach<'a>(
        &'a self,
        host_id: String,
        generation: Epoch,
        remote_host: String,
        remote_port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<BoxedForwardStream, ClientError>> + Send + 'a>>;
}

/// Production [`TcpForwardConnector`] backed by [`DaemonClient`].
pub struct DaemonTcpForwardConnector<L: DaemonLifecycle> {
    daemon: Arc<DaemonClient<L>>,
}

impl<L: DaemonLifecycle> DaemonTcpForwardConnector<L> {
    pub fn new(daemon: Arc<DaemonClient<L>>) -> Self {
        Self { daemon }
    }
}

impl<L: DaemonLifecycle> TcpForwardConnector for DaemonTcpForwardConnector<L> {
    fn precheck<'a>(
        &'a self,
        host_id: String,
        generation: Epoch,
    ) -> Pin<Box<dyn Future<Output = Result<(), ClientError>> + Send + 'a>> {
        Box::pin(async move {
            self.daemon
                .paired_host_operation(OperationRequest {
                    host_id,
                    generation,
                    operation: Operation::TcpForward,
                })
                .await
                .map(|_| ())
        })
    }

    fn attach<'a>(
        &'a self,
        host_id: String,
        generation: Epoch,
        remote_host: String,
        remote_port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<BoxedForwardStream, ClientError>> + Send + 'a>> {
        Box::pin(async move {
            let stream = self
                .daemon
                .attach_paired_tcp_forward(host_id, generation, remote_host, remote_port)
                .await?;
            Ok(Box::new(stream) as BoxedForwardStream)
        })
    }
}

/// Strict loopback target validator: accepts ONLY canonical `"127.0.0.1"` or `"::1"` and a
/// non-zero port. No DNS names, no wildcard bind addresses, no private LAN targets.
pub fn validate_loopback_forward_target(
    remote_host: &str,
    remote_port: u16,
) -> Result<&'static str, ClientError> {
    if remote_port == 0 {
        return Err(ClientError::local("INVALID_REQUEST"));
    }
    match remote_host.trim() {
        "127.0.0.1" => Ok("127.0.0.1"),
        "::1" => Ok("::1"),
        _ => Err(ClientError::local("INVALID_REQUEST")),
    }
}

/// Public snapshot of one active local port forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedForwardView {
    pub forward_id: String,
    pub host_id: String,
    pub generation: Epoch,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub fallback_ipv6_loopback: bool,
    pub created_at_ms: u64,
    pub active_connections: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ForwardKey {
    host_id: String,
    generation: Epoch,
    remote_host: &'static str,
    remote_port: u16,
    fallback_ipv6_loopback: bool,
}

struct ForwardEntry {
    forward_id: String,
    key: ForwardKey,
    local_port: u16,
    created_at_ms: u64,
    active_connections: Arc<AtomicUsize>,
    activity_seq: Arc<AtomicU64>,
    activity_notify: Arc<Notify>,
    cancel_tx: watch::Sender<bool>,
    accept_abort: tokio::task::AbortHandle,
}

#[derive(Default)]
struct ManagerState {
    entries: HashMap<String, ForwardEntry>,
    invalidation_seq: HashMap<String, u64>,
    revoked_watermarks: HashMap<String, Epoch>,
    reset_epoch: u64,
}

impl ForwardEntry {
    fn view(&self) -> PairedForwardView {
        PairedForwardView {
            forward_id: self.forward_id.clone(),
            host_id: self.key.host_id.clone(),
            generation: self.key.generation,
            local_port: self.local_port,
            remote_host: self.key.remote_host.to_string(),
            remote_port: self.key.remote_port,
            fallback_ipv6_loopback: self.key.fallback_ipv6_loopback,
            created_at_ms: self.created_at_ms,
            active_connections: self.active_connections.load(Ordering::Relaxed),
        }
    }
}

impl Drop for ForwardEntry {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        self.accept_abort.abort();
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// Returns `true` when an attach error should NOT trigger an alternate-loopback-family retry
/// (e.g., auth/revocation/capability failures that apply equally to `127.0.0.1` and `::1`).
fn is_non_fallback_error(err: &ClientError) -> bool {
    matches!(
        err.code.as_str(),
        "UNAUTHORIZED"
            | "TOKEN_EXPIRED"
            | "FORBIDDEN"
            | "STALE_HOST_GENERATION"
            | "PAIRED_HOST_STALE_GENERATION"
            | "PAIRED_HOST_UNAUTHORIZED"
            | "PAIRED_HOST_CAPABILITY_UNAVAILABLE"
            | "PAIRED_HOST_WRONG_MACHINE"
            | "PAIRED_HOST_INVALID_RESPONSE"
            | "REPAIR_REQUIRED"
            | "RATE_LIMITED"
            | "TIMEOUT"
            | "ATTACH_IDENTITY_UNAVAILABLE"
            | "MACHINE_GRANT_REQUIRED"
            | "MACHINE_ACCESS_REQUIRED"
            | "UNSUPPORTED_CAPABILITY"
            | "DAEMON_UPDATE_REQUIRED"
            | "DAEMON_UNAVAILABLE"
            | "INVALID_REQUEST"
    )
}

struct ActiveConnGuard {
    counter: Arc<AtomicUsize>,
    activity_seq: Arc<AtomicU64>,
    activity_notify: Arc<Notify>,
}

impl ActiveConnGuard {
    fn enter(
        counter: Arc<AtomicUsize>,
        activity_seq: Arc<AtomicU64>,
        activity_notify: Arc<Notify>,
    ) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        activity_seq.fetch_add(1, Ordering::AcqRel);
        activity_notify.notify_waiters();
        Self {
            counter,
            activity_seq,
            activity_notify,
        }
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.activity_seq.fetch_add(1, Ordering::AcqRel);
        let prev = self.counter.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.activity_notify.notify_waiters();
        }
    }
}

/// Manages local `127.0.0.1` TCP listeners forwarding into paired hosts over `tcp_forward_v1`.
pub struct PairedPortForwardManager<C: TcpForwardConnector> {
    connector: Arc<C>,
    state: Arc<Mutex<ManagerState>>,
    max_active_forwards: usize,
    max_conns_per_forward: usize,
    idle_ttl: Duration,
    attach_timeout: Duration,
}

impl<C: TcpForwardConnector> PairedPortForwardManager<C> {
    pub fn new(connector: Arc<C>) -> Self {
        Self::with_limits(
            connector,
            MAX_ACTIVE_FORWARDS,
            MAX_CONNS_PER_FORWARD,
            DEFAULT_IDLE_TTL,
        )
    }

    pub fn with_limits(
        connector: Arc<C>,
        max_active_forwards: usize,
        max_conns_per_forward: usize,
        idle_ttl: Duration,
    ) -> Self {
        Self {
            connector,
            state: Arc::new(Mutex::new(ManagerState::default())),
            max_active_forwards: max_active_forwards.max(1),
            max_conns_per_forward: max_conns_per_forward.max(1),
            idle_ttl,
            attach_timeout: DEFAULT_ATTACH_TIMEOUT,
        }
    }

    fn find_reusable<'a>(
        entries: &'a HashMap<String, ForwardEntry>,
        key: &ForwardKey,
    ) -> Option<&'a ForwardEntry> {
        entries
            .values()
            .find(|entry| entry.key == *key && !*entry.cancel_tx.borrow())
    }

    fn was_invalidated_in_flight(
        state: &ManagerState,
        host_id: &str,
        generation: Epoch,
        start_reset_epoch: u64,
        start_host_seq: u64,
    ) -> bool {
        if state.reset_epoch != start_reset_epoch {
            return true;
        }
        let current_seq = state.invalidation_seq.get(host_id).copied().unwrap_or(0);
        if current_seq == start_host_seq {
            return false;
        }
        state
            .revoked_watermarks
            .get(host_id)
            .is_none_or(|watermark| generation.0 <= watermark.0)
    }

    /// Starts (or reuses an identical active) local loopback listener for a paired host's
    /// loopback target port. Pre-checks `Operation::TcpForward` before binding locally.
    pub async fn start(
        &self,
        host_id: String,
        generation: Epoch,
        remote_host: String,
        remote_port: u16,
        preferred_local_port: Option<u16>,
        fallback_ipv6_loopback: bool,
    ) -> Result<PairedForwardView, ClientError> {
        if host_id.trim().is_empty() {
            return Err(ClientError::local("INVALID_REQUEST"));
        }
        let canonical_host = validate_loopback_forward_target(&remote_host, remote_port)?;
        let effective_fallback = fallback_ipv6_loopback && canonical_host == "127.0.0.1";
        let key = ForwardKey {
            host_id: host_id.clone(),
            generation,
            remote_host: canonical_host,
            remote_port,
            fallback_ipv6_loopback: effective_fallback,
        };

        // Fast path: reuse an identical active forward and refresh its idle deadline.
        let (start_reset_epoch, start_host_seq) = {
            let guard = self.state.lock();
            if let Some(existing) = Self::find_reusable(&guard.entries, &key) {
                existing.activity_seq.fetch_add(1, Ordering::AcqRel);
                existing.activity_notify.notify_waiters();
                return Ok(existing.view());
            }
            if guard.entries.len() >= self.max_active_forwards {
                return Err(ClientError::local("FORWARD_LIMIT_REACHED"));
            }
            (
                guard.reset_epoch,
                guard.invalidation_seq.get(&host_id).copied().unwrap_or(0),
            )
        };

        // Fail fast before opening any local socket if the host is offline, revoked, or lacks
        // `tcp_forward_v1`, and warm the daemon's capability cache before parallel page fetches.
        self.connector.precheck(host_id.clone(), generation).await?;

        // Re-check invalidation, dedup, and limit after the precheck await.
        {
            let guard = self.state.lock();
            if Self::was_invalidated_in_flight(
                &guard,
                &host_id,
                generation,
                start_reset_epoch,
                start_host_seq,
            ) {
                return Err(ClientError::local("PAIRED_HOST_STALE_GENERATION"));
            }
            if let Some(existing) = Self::find_reusable(&guard.entries, &key) {
                existing.activity_seq.fetch_add(1, Ordering::AcqRel);
                existing.activity_notify.notify_waiters();
                return Ok(existing.view());
            }
            if guard.entries.len() >= self.max_active_forwards {
                return Err(ClientError::local("FORWARD_LIMIT_REACHED"));
            }
        }

        let listener = bind_loopback_listener(preferred_local_port)
            .await
            .map_err(|_| ClientError::local("LOCAL_BIND_FAILED"))?;
        let local_port = listener
            .local_addr()
            .map_err(|_| ClientError::local("LOCAL_BIND_FAILED"))?
            .port();

        let forward_id = uuid::Uuid::new_v4().to_string();
        let created_at_ms = now_epoch_ms();
        let active_connections = Arc::new(AtomicUsize::new(0));
        let activity_seq = Arc::new(AtomicU64::new(0));
        let activity_notify = Arc::new(Notify::new());
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let mut guard = self.state.lock();
        if Self::was_invalidated_in_flight(
            &guard,
            &host_id,
            generation,
            start_reset_epoch,
            start_host_seq,
        ) {
            return Err(ClientError::local("PAIRED_HOST_STALE_GENERATION"));
        }
        if let Some(existing) = Self::find_reusable(&guard.entries, &key) {
            existing.activity_seq.fetch_add(1, Ordering::AcqRel);
            existing.activity_notify.notify_waiters();
            return Ok(existing.view());
        }
        if guard.entries.len() >= self.max_active_forwards {
            return Err(ClientError::local("FORWARD_LIMIT_REACHED"));
        }

        let task_state = Arc::clone(&self.state);
        let task_connector = Arc::clone(&self.connector);
        let task_forward_id = forward_id.clone();
        let task_host_id = host_id;
        let task_active = Arc::clone(&active_connections);
        let task_activity_seq = Arc::clone(&activity_seq);
        let task_notify = Arc::clone(&activity_notify);
        let task_cancel_tx = cancel_tx.clone();
        let max_conns = self.max_conns_per_forward;
        let idle_ttl = self.idle_ttl;
        let attach_timeout = self.attach_timeout;

        let accept_abort = ferryx_foundation::task::spawn(async move {
            run_accept_loop(
                listener,
                task_connector,
                task_state,
                task_forward_id,
                task_host_id,
                generation,
                canonical_host,
                remote_port,
                effective_fallback,
                task_active,
                task_activity_seq,
                task_notify,
                task_cancel_tx,
                cancel_rx,
                max_conns,
                idle_ttl,
                attach_timeout,
            )
            .await;
        })
        .abort_handle();

        let entry = ForwardEntry {
            forward_id: forward_id.clone(),
            key,
            local_port,
            created_at_ms,
            active_connections,
            activity_seq,
            activity_notify,
            cancel_tx,
            accept_abort,
        };
        let view = entry.view();
        guard.entries.insert(forward_id, entry);
        Ok(view)
    }

    /// Lists all active forwards ordered oldest-first for stable UI rendering.
    pub fn list(&self) -> Vec<PairedForwardView> {
        let mut views: Vec<PairedForwardView> = self
            .state
            .lock()
            .entries
            .values()
            .map(ForwardEntry::view)
            .collect();
        views.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.forward_id.cmp(&b.forward_id))
        });
        views
    }

    /// Stops one active forward and cancels all of its in-flight connections immediately.
    pub fn stop(&self, forward_id: &str) -> bool {
        self.state.lock().entries.remove(forward_id).is_some()
    }

    /// Stops every active forward immediately.
    pub fn stop_all(&self) -> usize {
        let mut guard = self.state.lock();
        let count = guard.entries.len();
        guard.entries.clear();
        guard.reset_epoch = guard.reset_epoch.saturating_add(1);
        count
    }

    /// Invalidates any forwards whose host was removed, revoked, forgotten, or moved to a new
    /// pairing generation. Routine `"reset"` events are NOT global wipes; callers should fetch
    /// the current inventory snapshot and invoke [`Self::reconcile_against_live_hosts`].
    pub fn reconcile_inventory_change(
        &self,
        event_type: &str,
        host_id: Option<&str>,
        generation: Option<Epoch>,
        is_paired: Option<bool>,
    ) -> usize {
        let mut guard = self.state.lock();
        let before = guard.entries.len();
        let normalized_type = event_type.trim().to_ascii_lowercase();
        if normalized_type == "cleared" {
            guard.entries.clear();
            guard.reset_epoch = guard.reset_epoch.saturating_add(1);
            return before;
        }
        if normalized_type == "reset" {
            return 0;
        }
        let Some(target_host_id) = host_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return 0;
        };
        let revoke_all_for_host = matches!(
            normalized_type.as_str(),
            "remove" | "removed" | "revoke" | "revoked" | "forget" | "forgotten"
        ) || is_paired == Some(false);

        if revoke_all_for_host {
            let seq = guard
                .invalidation_seq
                .entry(target_host_id.to_owned())
                .or_insert(0);
            *seq = seq.saturating_add(1);
            if let Some(revoked_gen) = generation {
                guard
                    .revoked_watermarks
                    .entry(target_host_id.to_owned())
                    .and_modify(|existing| {
                        if revoked_gen.0 > existing.0 {
                            *existing = revoked_gen;
                        }
                    })
                    .or_insert(revoked_gen);
                guard.entries.retain(|_, entry| {
                    !(entry.key.host_id == target_host_id
                        && entry.key.generation.0 <= revoked_gen.0)
                });
            } else {
                guard
                    .revoked_watermarks
                    .insert(target_host_id.to_owned(), Epoch(u64::MAX));
                guard
                    .entries
                    .retain(|_, entry| entry.key.host_id != target_host_id);
            }
            return before.saturating_sub(guard.entries.len());
        }

        if let Some(current_gen) = generation {
            let seq = guard
                .invalidation_seq
                .entry(target_host_id.to_owned())
                .or_insert(0);
            *seq = seq.saturating_add(1);
            if is_paired == Some(true) {
                guard.revoked_watermarks.insert(
                    target_host_id.to_owned(),
                    Epoch(current_gen.0.saturating_sub(1)),
                );
            }
            guard.entries.retain(|_, entry| {
                entry.key.host_id != target_host_id || entry.key.generation == current_gen
            });
        }
        before.saturating_sub(guard.entries.len())
    }

    /// Reconciles active forwards against a full live inventory snapshot (used after `"reset"`
    /// events so healthy forwards on unaffected hosts stay open while stale/unpaired hosts close).
    pub fn reconcile_against_live_hosts(&self, live_hosts: &[(String, Epoch, bool)]) -> usize {
        let live_map: HashMap<&str, (Epoch, bool)> = live_hosts
            .iter()
            .map(|(id, gen, is_paired)| (id.as_str(), (*gen, *is_paired)))
            .collect();
        let mut guard = self.state.lock();
        let before = guard.entries.len();
        let mut invalidated_hosts: Vec<(String, Epoch)> = Vec::new();
        guard
            .entries
            .retain(|_, entry| match live_map.get(entry.key.host_id.as_str()) {
                Some(&(current_gen, true)) if entry.key.generation == current_gen => true,
                Some(&(current_gen, false)) => {
                    invalidated_hosts.push((
                        entry.key.host_id.clone(),
                        Epoch(current_gen.0.max(entry.key.generation.0)),
                    ));
                    false
                }
                Some(&(current_gen, true)) => {
                    invalidated_hosts.push((
                        entry.key.host_id.clone(),
                        Epoch(current_gen.0.saturating_sub(1).max(entry.key.generation.0)),
                    ));
                    false
                }
                None => {
                    invalidated_hosts.push((entry.key.host_id.clone(), Epoch(u64::MAX)));
                    false
                }
            });
        for (host_id, watermark) in invalidated_hosts {
            let seq = guard.invalidation_seq.entry(host_id.clone()).or_insert(0);
            *seq = seq.saturating_add(1);
            guard
                .revoked_watermarks
                .entry(host_id)
                .and_modify(|existing| {
                    if watermark.0 > existing.0 {
                        *existing = watermark;
                    }
                })
                .or_insert(watermark);
        }
        before.saturating_sub(guard.entries.len())
    }

    /// Convenience entrypoint for JSON payloads arriving on `paired_host_inventory_changed`.
    pub fn reconcile_inventory_payload(&self, payload: &serde_json::Value) -> usize {
        let event_type = payload
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let host_obj = payload.get("host").and_then(serde_json::Value::as_object);
        let host_id = payload
            .get("hostId")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                host_obj
                    .and_then(|h| h.get("hostId"))
                    .and_then(serde_json::Value::as_str)
            });
        let generation_raw = payload
            .get("generation")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                host_obj
                    .and_then(|h| h.get("generation"))
                    .and_then(serde_json::Value::as_str)
            });
        let generation = generation_raw
            .and_then(|raw| raw.parse::<u64>().ok())
            .map(Epoch);
        let is_paired = host_obj
            .and_then(|h| h.get("authStatus"))
            .and_then(serde_json::Value::as_str)
            .map(|status| status == "paired");
        self.reconcile_inventory_change(event_type, host_id, generation, is_paired)
    }
}

async fn bind_loopback_listener(preferred_local_port: Option<u16>) -> std::io::Result<TcpListener> {
    if let Some(port) = preferred_local_port.filter(|&p| p > 0) {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::AddrInUse
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::AddrNotAvailable
                ) => {}
            Err(err) => return Err(err),
        }
    }
    let ephemeral = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    TcpListener::bind(ephemeral).await
}

#[allow(clippy::too_many_arguments)]
async fn run_accept_loop<C: TcpForwardConnector>(
    listener: TcpListener,
    connector: Arc<C>,
    state: Arc<Mutex<ManagerState>>,
    forward_id: String,
    host_id: String,
    generation: Epoch,
    remote_host: &'static str,
    remote_port: u16,
    fallback_ipv6_loopback: bool,
    active_connections: Arc<AtomicUsize>,
    activity_seq: Arc<AtomicU64>,
    activity_notify: Arc<Notify>,
    cancel_tx: watch::Sender<bool>,
    mut cancel_rx: watch::Receiver<bool>,
    max_conns_per_forward: usize,
    idle_ttl: Duration,
    attach_timeout: Duration,
) {
    let conn_sem = Arc::new(Semaphore::new(max_conns_per_forward));
    let prefer_ipv6 = Arc::new(AtomicBool::new(remote_host == "::1"));
    let mut last_seen_activity = activity_seq.load(Ordering::Acquire);
    let idle_deadline = tokio::time::sleep(idle_ttl);
    tokio::pin!(idle_deadline);

    loop {
        tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => {
                break;
            }
            _ = &mut idle_deadline => {
                let mut guard = state.lock();
                let current_activity = activity_seq.load(Ordering::Acquire);
                if active_connections.load(Ordering::Acquire) == 0
                    && current_activity == last_seen_activity
                {
                    let _ = cancel_tx.send(true);
                    guard.entries.remove(&forward_id);
                    break;
                }
                drop(guard);
                last_seen_activity = current_activity;
                idle_deadline.as_mut().reset(tokio::time::Instant::now() + idle_ttl);
            }
            _ = activity_notify.notified() => {
                last_seen_activity = activity_seq.load(Ordering::Acquire);
                idle_deadline.as_mut().reset(tokio::time::Instant::now() + idle_ttl);
            }
            accepted = listener.accept() => {
                last_seen_activity = activity_seq.load(Ordering::Acquire);
                idle_deadline.as_mut().reset(tokio::time::Instant::now() + idle_ttl);
                let (mut local_tcp, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::InvalidInput
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::NotConnected
                        ) || listener.local_addr().is_err()
                        {
                            let _ = cancel_tx.send(true);
                            state.lock().entries.remove(&forward_id);
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    drop(local_tcp);
                    continue;
                };
                let conn_connector = Arc::clone(&connector);
                let conn_host_id = host_id.clone();
                let conn_active = Arc::clone(&active_connections);
                let conn_activity_seq = Arc::clone(&activity_seq);
                let conn_notify = Arc::clone(&activity_notify);
                let mut conn_cancel = cancel_rx.clone();
                let conn_prefer_ipv6 = Arc::clone(&prefer_ipv6);
                ferryx_foundation::task::spawn(async move {
                    let _permit = permit;
                    let _guard = ActiveConnGuard::enter(conn_active, conn_activity_seq, conn_notify);
                    let _ = local_tcp.set_nodelay(true);
                    let upstream = tokio::select! {
                        biased;
                        _ = wait_cancelled(&mut conn_cancel) => return,
                        res = tokio::time::timeout(
                            attach_timeout,
                            attach_with_loopback_fallback(
                                &*conn_connector,
                                &conn_host_id,
                                generation,
                                remote_host,
                                remote_port,
                                fallback_ipv6_loopback,
                                &conn_prefer_ipv6,
                            ),
                        ) => match res {
                            Ok(Ok(stream)) => stream,
                            Ok(Err(_)) | Err(_) => return,
                        },
                    };
                    let mut upstream = upstream;
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(&mut conn_cancel) => {}
                        _ = tokio::io::copy_bidirectional(&mut local_tcp, &mut upstream) => {}
                    }
                });
            }
        }
    }
}

async fn attach_with_loopback_fallback<C: TcpForwardConnector>(
    connector: &C,
    host_id: &str,
    generation: Epoch,
    canonical_host: &'static str,
    remote_port: u16,
    fallback_ipv6_loopback: bool,
    prefer_ipv6: &AtomicBool,
) -> Result<BoxedForwardStream, ClientError> {
    if !fallback_ipv6_loopback {
        return connector
            .attach(
                host_id.to_owned(),
                generation,
                canonical_host.to_owned(),
                remote_port,
            )
            .await;
    }

    let first_is_ipv6 = prefer_ipv6.load(Ordering::Relaxed);
    let (first_host, second_host) = if first_is_ipv6 {
        ("::1", "127.0.0.1")
    } else {
        ("127.0.0.1", "::1")
    };

    match connector
        .attach(
            host_id.to_owned(),
            generation,
            first_host.to_owned(),
            remote_port,
        )
        .await
    {
        Ok(stream) => Ok(stream),
        Err(first_err) if !is_non_fallback_error(&first_err) => {
            match connector
                .attach(
                    host_id.to_owned(),
                    generation,
                    second_host.to_owned(),
                    remote_port,
                )
                .await
            {
                Ok(stream) => {
                    prefer_ipv6.store(!first_is_ipv6, Ordering::Relaxed);
                    Ok(stream)
                }
                Err(_) => Err(first_err),
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct MockConnector {
        precheck_error: Mutex<Option<ClientError>>,
        fail_hosts: Mutex<Vec<String>>,
        attached_targets: Mutex<Vec<(String, u16)>>,
        hang_upstream: AtomicBool,
    }

    impl MockConnector {
        fn new() -> Self {
            Self {
                precheck_error: Mutex::new(None),
                fail_hosts: Mutex::new(Vec::new()),
                attached_targets: Mutex::new(Vec::new()),
                hang_upstream: AtomicBool::new(false),
            }
        }
    }

    impl TcpForwardConnector for MockConnector {
        fn precheck<'a>(
            &'a self,
            _host_id: String,
            _generation: Epoch,
        ) -> Pin<Box<dyn Future<Output = Result<(), ClientError>> + Send + 'a>> {
            let err = self.precheck_error.lock().clone();
            Box::pin(async move {
                match err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            })
        }

        fn attach<'a>(
            &'a self,
            _host_id: String,
            _generation: Epoch,
            remote_host: String,
            remote_port: u16,
        ) -> Pin<Box<dyn Future<Output = Result<BoxedForwardStream, ClientError>> + Send + 'a>>
        {
            self.attached_targets
                .lock()
                .push((remote_host.clone(), remote_port));
            let should_fail = self.fail_hosts.lock().contains(&remote_host);
            let hang = self.hang_upstream.load(Ordering::Relaxed);
            Box::pin(async move {
                if should_fail {
                    return Err(ClientError::local("HOST_UNAVAILABLE"));
                }
                let (client_side, mut server_side) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    if hang {
                        let _ = server_side.write_all(b"READY").await;
                        std::future::pending::<()>().await;
                    } else {
                        let mut buf = [0u8; 256];
                        while let Ok(n) = server_side.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if server_side.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                });
                Ok(Box::new(client_side) as BoxedForwardStream)
            })
        }
    }

    #[test]
    fn validates_canonical_loopback_targets_only() {
        assert_eq!(
            validate_loopback_forward_target("127.0.0.1", 3000).unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            validate_loopback_forward_target("::1", 8080).unwrap(),
            "::1"
        );
        for bad in [
            "localhost",
            "[::1]",
            "0.0.0.0",
            "10.0.0.1",
            "169.254.169.254",
            "example.com",
            "",
        ] {
            assert_eq!(
                validate_loopback_forward_target(bad, 3000)
                    .unwrap_err()
                    .code,
                "INVALID_REQUEST",
                "target {bad} must be rejected"
            );
        }
        assert_eq!(
            validate_loopback_forward_target("127.0.0.1", 0)
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );
    }

    #[tokio::test]
    async fn forwards_bytes_dedups_and_falls_back_from_ipv4_to_ipv6() {
        let connector = Arc::new(MockConnector::new());
        connector.fail_hosts.lock().push("127.0.0.1".into());
        let mgr = PairedPortForwardManager::new(Arc::clone(&connector));

        let view = mgr
            .start(
                "host-pro".into(),
                Epoch(5),
                "127.0.0.1".into(),
                5173,
                None,
                true,
            )
            .await
            .expect("start forward");
        let dup = mgr
            .start(
                "host-pro".into(),
                Epoch(5),
                "127.0.0.1".into(),
                5173,
                None,
                true,
            )
            .await
            .expect("dedup forward");
        assert_eq!(view.forward_id, dup.forward_id);
        assert_eq!(view.local_port, dup.local_port);

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", view.local_port))
            .await
            .expect("connect local");
        stream.write_all(b"hello-pro").await.unwrap();
        let mut resp = [0u8; 9];
        stream.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"hello-pro");

        let targets = connector.attached_targets.lock().clone();
        assert_eq!(
            targets,
            vec![("127.0.0.1".into(), 5173), ("::1".into(), 5173)]
        );
        mgr.stop_all();
    }

    #[tokio::test]
    async fn precheck_failure_refuses_before_binding() {
        let connector = Arc::new(MockConnector::new());
        *connector.precheck_error.lock() = Some(ClientError::local("UNSUPPORTED_CAPABILITY"));
        let mgr = PairedPortForwardManager::new(Arc::clone(&connector));
        let err = mgr
            .start(
                "host-pro".into(),
                Epoch(1),
                "127.0.0.1".into(),
                3000,
                None,
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "UNSUPPORTED_CAPABILITY");
        assert!(mgr.list().is_empty());
    }

    #[tokio::test]
    async fn addr_in_use_falls_back_to_ephemeral_port() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let busy_port = occupied.local_addr().unwrap().port();
        let mgr = PairedPortForwardManager::new(Arc::new(MockConnector::new()));
        let view = mgr
            .start(
                "host-pro".into(),
                Epoch(1),
                "127.0.0.1".into(),
                3000,
                Some(busy_port),
                false,
            )
            .await
            .expect("fallback ephemeral");
        assert_ne!(view.local_port, busy_port);
        assert!(view.local_port > 0);
        mgr.stop_all();
        drop(occupied);
    }

    #[tokio::test]
    async fn stop_and_inventory_invalidation_terminate_active_connections() {
        let connector = Arc::new(MockConnector::new());
        connector.hang_upstream.store(true, Ordering::Relaxed);
        let mgr = PairedPortForwardManager::new(Arc::clone(&connector));

        let view = mgr
            .start(
                "host-pro".into(),
                Epoch(3),
                "127.0.0.1".into(),
                4000,
                None,
                false,
            )
            .await
            .expect("start");
        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", view.local_port))
            .await
            .expect("connect");
        let mut ready = [0u8; 5];
        conn.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, b"READY");

        // Inventory generation bump invalidates old generation and closes the live TCP stream.
        let removed = mgr.reconcile_inventory_payload(&serde_json::json!({
            "type": "upsert",
            "host": { "hostId": "host-pro", "generation": "4", "authStatus": "paired" }
        }));
        assert_eq!(removed, 1);
        assert!(mgr.list().is_empty());

        let mut eof_buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), conn.read(&mut eof_buf))
            .await
            .expect("connection must close promptly on invalidation")
            .expect("eof read");
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn idle_ttl_closes_unused_forward_automatically() {
        let mgr = PairedPortForwardManager::with_limits(
            Arc::new(MockConnector::new()),
            MAX_ACTIVE_FORWARDS,
            MAX_CONNS_PER_FORWARD,
            Duration::from_millis(60),
        );
        let view = mgr
            .start(
                "host-pro".into(),
                Epoch(1),
                "127.0.0.1".into(),
                3000,
                None,
                false,
            )
            .await
            .expect("start");
        assert_eq!(mgr.list().len(), 1);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            mgr.list().is_empty(),
            "idle forward {} should auto-close",
            view.forward_id
        );
    }

    #[tokio::test]
    async fn reset_preserves_healthy_forwards_and_stale_generation_revoke_preserves_newer_generation(
    ) {
        let mgr = PairedPortForwardManager::new(Arc::new(MockConnector::new()));
        let pro = mgr
            .start(
                "host-pro".into(),
                Epoch(5),
                "127.0.0.1".into(),
                3000,
                None,
                false,
            )
            .await
            .expect("start pro");
        let studio = mgr
            .start(
                "host-studio".into(),
                Epoch(2),
                "127.0.0.1".into(),
                4000,
                None,
                false,
            )
            .await
            .expect("start studio");

        // Routine "reset" does not blindly wipe healthy forwards.
        assert_eq!(mgr.reconcile_inventory_change("reset", None, None, None), 0);
        assert_eq!(mgr.list().len(), 2);

        // Delayed forget for old generation 4 does NOT kill live generation 5.
        assert_eq!(
            mgr.reconcile_inventory_change("forget", Some("host-pro"), Some(Epoch(4)), None),
            0
        );
        assert_eq!(mgr.list().len(), 2);

        // Snapshot reconciliation removes only missing/unpaired/generation-mismatched hosts.
        let pruned = mgr.reconcile_against_live_hosts(&[
            ("host-pro".into(), Epoch(5), true),
            ("host-studio".into(), Epoch(2), false),
        ]);
        assert_eq!(pruned, 1);
        let remaining = mgr.list();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].forward_id, pro.forward_id);
        assert_ne!(remaining[0].forward_id, studio.forward_id);

        mgr.stop_all();
    }

    #[tokio::test]
    async fn in_flight_start_is_rejected_if_host_revoked_during_precheck() {
        struct DelayedConnector {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }
        impl TcpForwardConnector for DelayedConnector {
            fn precheck<'a>(
                &'a self,
                _host_id: String,
                _generation: Epoch,
            ) -> Pin<Box<dyn Future<Output = Result<(), ClientError>> + Send + 'a>> {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                })
            }
            fn attach<'a>(
                &'a self,
                _host_id: String,
                _generation: Epoch,
                _remote_host: String,
                _remote_port: u16,
            ) -> Pin<Box<dyn Future<Output = Result<BoxedForwardStream, ClientError>> + Send + 'a>>
            {
                Box::pin(async move { Err(ClientError::local("HOST_UNAVAILABLE")) })
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mgr = Arc::new(PairedPortForwardManager::new(Arc::new(DelayedConnector {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        })));
        let start_task = {
            let mgr = Arc::clone(&mgr);
            tokio::spawn(async move {
                mgr.start(
                    "host-pro".into(),
                    Epoch(3),
                    "127.0.0.1".into(),
                    3000,
                    None,
                    false,
                )
                .await
            })
        };
        entered.notified().await;
        mgr.reconcile_inventory_change("revoke", Some("host-pro"), Some(Epoch(3)), Some(false));
        release.notify_one();

        let err = start_task.await.unwrap().unwrap_err();
        assert_eq!(err.code, "PAIRED_HOST_STALE_GENERATION");
        assert!(mgr.list().is_empty());
    }
}
