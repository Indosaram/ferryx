//! Single-writer broker host owned by one Ferryx daemon generation.
//!
//! `Broker::start` acquires `<home>/broker.lock` and keeps it until [`VaultBrokerHost::stop`].
//! A second host in the same home reports `BROKER_BUSY` and leaves the first untouched. All
//! blocking filesystem, keystore, SQLite and identity work runs on a blocking worker, so no
//! executor thread is held across it.
//!
//! Only the agent surface is bound. Owner operations reach the broker through the daemon's
//! `VaultOwnerV1` request, so no second local client can drive the owner surface directly.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::approvers::{ApproverRequest, ApproverRequests, VAULT_APPROVER_REQUESTS_EVENT};
use crate::peer_gate::{GatedPeer, PeerConnection, PeerGate};
pub use ferryx_daemon_client::vault::broker_host::{
    VaultBrokerErrorCode, VaultBrokerStatus, VAULT_BROKER_CAPABILITY,
};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_paired_host_runtime::service::PairedHostService;
use keyferryx_core::presence::Presence;
use keyferryx_core::service::holder::Holder;
use keyferryx_core::service::protocol::{Envelope, Principal};
use keyferryx_core::service::{device_id, identity_store, Broker, BrokerConfig};
use tokio::task::JoinSet;

/// Unix rendezvous of the broker's agent surface, beside `daemon.sock`.
pub const VAULT_AGENT_SOCKET_FILE: &str = "vault-agent.sock";
/// Windows rendezvous of the broker's loopback agent surface.
pub const VAULT_AGENT_PORT_FILE: &str = "vault-agent.port";
/// Per-boot credential for the Windows loopback surface; presented in the broker's `hello`.
pub const VAULT_AGENT_TOKEN_FILE: &str = "vault-agent.token";
/// Runtime rendezvous exported to a pane when the broker is active.
#[cfg(unix)]
#[must_use]
pub fn session_socket() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join(VAULT_AGENT_SOCKET_FILE)
}

/// Runtime rendezvous exported to a pane when the broker is active.
#[cfg(not(unix))]
#[must_use]
pub fn session_socket() -> PathBuf {
    ferryx_foundation::runtime_paths::get_runtime_dir().join(VAULT_AGENT_PORT_FILE)
}

/// How long a successor retries a writer lock its predecessor is still releasing.
pub const BROKER_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on the listener join during a handover drain.
///
/// `Broker::shutdown` bounds its own in-flight wait, but the listener tasks joined afterwards
/// include the per-connection task serving the owner request: a `device.approve` sitting in the
/// OS presence prompt can hold that task for `DEFAULT_PRESENCE_TIMEOUT` (120 s). Without a bound
/// here a handover inherits that wait and the successor generation cannot take `broker.lock`.
pub const BROKER_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
const BROKER_ACQUIRE_RETRY: Duration = Duration::from_millis(100);
const REVOCATION_DRAIN_TIMEOUT: Duration = Duration::from_millis(750);
/// Close-time revocations a stopped generation could not flush, persisted for its successor.
///
/// A capability lives in the broker's own store, not in the daemon's memory, so the generation that
/// holds `broker.lock` next honors whatever survives. An unflushed revocation therefore has to
/// outlive the process that failed it instead of being logged and forgotten.
pub const PENDING_REVOCATIONS_FILE: &str = "vault-pending-revocations.json";

/// Host errors are typed at the IPC boundary; their messages never carry secrets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaultBrokerError {
    Busy,
    KeychainUnavailable,
    Unavailable,
    DeviceSync(super::device_sync::DeviceSyncError),
}

impl VaultBrokerError {
    /// Stable wire code for callers of `VaultOwnerV1`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Busy => "BROKER_BUSY",
            Self::KeychainUnavailable => "KEYCHAIN_UNAVAILABLE",
            Self::Unavailable => "BROKER_UNAVAILABLE",
            Self::DeviceSync(error) => error.code(),
        }
    }

    const fn status_code(self) -> VaultBrokerErrorCode {
        match self {
            Self::Busy => VaultBrokerErrorCode::BrokerBusy,
            Self::KeychainUnavailable => VaultBrokerErrorCode::KeychainUnavailable,
            Self::Unavailable | Self::DeviceSync(_) => VaultBrokerErrorCode::BrokerUnavailable,
        }
    }
}

fn map_start_error(error: &keyferryx_core::service::BrokerError) -> VaultBrokerError {
    match error {
        keyferryx_core::service::BrokerError::Busy => VaultBrokerError::Busy,
        keyferryx_core::service::BrokerError::Identity(_) => VaultBrokerError::KeychainUnavailable,
        _ => VaultBrokerError::Unavailable,
    }
}

/// Creates the broker home, owner-only on unix, leaving an existing directory untouched.
fn create_private_home(home: &Path) -> std::io::Result<()> {
    if home.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(home)
}

/// Runs blocking vault work on a worker thread, keeping its distinct error type.
async fn blocking<T, E, F>(operation: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<VaultBrokerError> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    match ferryx_foundation::task::spawn_blocking(operation).await {
        Ok(result) => result,
        Err(error) => {
            tracing::error!(%error, "Vault blocking worker failed");
            Err(VaultBrokerError::Unavailable.into())
        }
    }
}

/// Runs an async broker operation whose internals do synchronous presence, SQLite and audit
/// work on a worker thread. The nested `block_on` keeps those blocking steps off executor threads.
async fn blocking_async<T, E, F, Fut>(operation: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<VaultBrokerError> + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, E>> + Send,
{
    let runtime = tokio::runtime::Handle::current();
    blocking(move || runtime.block_on(operation())).await
}

pub use crate::vault_home;

/// Coordinates remembered by a slot so `restart_after_abort` re-acquires the same vault home
/// and agent rendezvous without consulting process-global env vars.
#[derive(Clone)]
struct RestartTarget {
    home: PathBuf,
    runtime: PathBuf,
    presence: Arc<dyn Presence>,
    /// Handler the broker was started with, so a restart re-advertises `browserFill` instead of
    /// silently coming back without it.
    browser_fill_handler: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
    /// Who may ask what on the agent surface; kept so a restart stays gated.
    peer_gate: Option<Arc<dyn PeerGate>>,
    /// Identity store a test injected in place of keyferryx's platform selection. Test builds
    /// only: production always opens the store keyferryx picks for `home`.
    #[cfg(any(test, feature = "test-support"))]
    identity: Option<Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>>,
}

impl RestartTarget {
    /// The identity store this broker generation runs on.
    fn identity_store(
        &self,
    ) -> Result<
        Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
        keyferryx_core::identity::IdentityError,
    > {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(identity) = &self.identity {
            return Ok(Arc::clone(identity));
        }
        identity_store(&self.home).or_else(|error| {
            // A server without a keystore can still use another machine's vault. An unreadable
            // holder setting is not a reason to open the weaker store.
            if !matches!(super::holder::load(&self.home), Ok(Some(_))) {
                return Err(error);
            }
            let store = keyferryx_core::identity::FileStore::for_holder_client(&self.home)?;
            Ok(Arc::new(store) as Arc<_>)
        })
    }
}

/// One daemon generation's ownership of the broker. Dropping it does not release the writer
/// lock: only [`VaultBrokerHost::stop`] / [`VaultBrokerHost::drain_for_handover`] drains
/// in-flight requests, flushes leases and audit, and drops the guard, which is what stops a
/// handover from forking the audit chain.
pub struct VaultBrokerHost {
    broker: Option<Arc<Broker>>,
    tasks: Option<JoinSet<()>>,
    status: VaultBrokerStatus,
    target: RestartTarget,
}

impl VaultBrokerHost {
    /// Starts the broker at the daemon's runtime rendezvous.
    ///
    /// A degraded start leaves the daemon running; the reason is visible through
    /// [`VaultBrokerHost::status`] and never touches another owner's vault.
    pub async fn start(home: PathBuf) -> Self {
        Self::start_with_browser_fill_handler(home, None).await
    }

    /// Like [`Self::start`], but installs an optional browser fill handler.
    pub async fn start_with_browser_fill_handler(
        home: PathBuf,
        browser_fill_handler: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
    ) -> Self {
        let runtime = ferryx_foundation::runtime_paths::get_runtime_dir();
        Self::start_in_with_browser_fill(
            home,
            runtime,
            super::broker_presence(),
            BROKER_ACQUIRE_TIMEOUT,
            browser_fill_handler,
        )
        .await
    }

    /// [`Self::start_with_browser_fill_handler`] with every agent connection gated by
    /// `peer_gate` from the first one accepted.
    pub async fn start_gated(
        home: PathBuf,
        browser_fill_handler: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
        peer_gate: Option<Arc<dyn PeerGate>>,
    ) -> Self {
        let target = RestartTarget {
            home,
            runtime: ferryx_foundation::runtime_paths::get_runtime_dir(),
            presence: super::broker_presence(),
            browser_fill_handler,
            peer_gate,
            #[cfg(any(test, feature = "test-support"))]
            identity: None,
        };
        Self::start_target(target, BROKER_ACQUIRE_TIMEOUT).await
    }

    /// Starts the broker with explicit runtime directory, presence and lock-wait budget.
    ///
    /// The runtime directory is a parameter so a test can bind its own agent socket instead of
    /// the one a live daemon serves.
    pub async fn start_in(
        home: PathBuf,
        runtime: PathBuf,
        presence: Arc<dyn Presence>,
        wait: Duration,
    ) -> Self {
        Self::start_in_with_browser_fill(home, runtime, presence, wait, None).await
    }

    /// Like [`Self::start_in`], but installs an optional browser fill handler so the broker
    /// advertises `browserFill` and can service `browser_fill` agent requests. `None` preserves
    /// the previous degraded/unsupported behavior.
    pub async fn start_in_with_browser_fill(
        home: PathBuf,
        runtime: PathBuf,
        presence: Arc<dyn Presence>,
        wait: Duration,
        browser_fill_handler: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
    ) -> Self {
        let target = RestartTarget {
            home,
            runtime,
            presence,
            browser_fill_handler,
            peer_gate: None,
            #[cfg(any(test, feature = "test-support"))]
            identity: None,
        };
        Self::start_target(target, wait).await
    }

    /// Like [`Self::start_in`], but the broker keeps its identity in `identity` instead of the
    /// store keyferryx selects for the platform (on macOS the login keychain, which is locked in
    /// an SSH or launchd background session). Test builds only.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn start_in_with_identity(
        home: PathBuf,
        runtime: PathBuf,
        presence: Arc<dyn Presence>,
        wait: Duration,
        identity: Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
    ) -> Self {
        Self::start_in_with_identity_gated(home, runtime, presence, wait, identity, None).await
    }

    /// [`Self::start_in_with_identity`] with a peer gate on the agent surface. Test builds only.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn start_in_with_identity_gated(
        home: PathBuf,
        runtime: PathBuf,
        presence: Arc<dyn Presence>,
        wait: Duration,
        identity: Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
        peer_gate: Option<Arc<dyn PeerGate>>,
    ) -> Self {
        let target = RestartTarget {
            home,
            runtime,
            presence,
            browser_fill_handler: None,
            peer_gate,
            identity: Some(identity),
        };
        Self::start_target(target, wait).await
    }

    async fn start_target(target: RestartTarget, wait: Duration) -> Self {
        let deadline = Instant::now() + wait;
        loop {
            let attempt = {
                let target = target.clone();
                blocking(move || {
                    // A first start has no vault home yet. `device_id` writes `<home>/device.id` and the
                    // file identity writes `<home>/identity.age`; neither creates the directory, so
                    // without this a fresh install reported KEYCHAIN_UNAVAILABLE forever.
                    create_private_home(&target.home).map_err(|_| VaultBrokerError::Unavailable)?;
                    let store = target
                        .identity_store()
                        .map_err(|_| VaultBrokerError::KeychainUnavailable)?;
                    let device = device_id(&target.home)
                        .map_err(|_| VaultBrokerError::KeychainUnavailable)?;
                    let mut config = BrokerConfig::new(target.home, device, store);
                    if let Some(handler) = target.browser_fill_handler {
                        config = config.with_browser_fill_handler(handler);
                    }
                    Broker::start(config, target.presence).map_err(|error| map_start_error(&error))
                })
                .await
            };
            let error = match attempt {
                Ok(broker) => return Self::from_broker(broker, target).await,
                Err(error) => error,
            };
            // Only a lock its predecessor is still draining is worth waiting for.
            if error != VaultBrokerError::Busy || Instant::now() >= deadline {
                return Self::degraded(target, error);
            }
            tokio::time::sleep(BROKER_ACQUIRE_RETRY).await;
        }
    }

    async fn from_broker(broker: Arc<Broker>, target: RestartTarget) -> Self {
        // Startup-safe join recovery: resolve durable bind-intent records without network.
        // PushingLocalBatches remains parked for explicit confirm retry (needs transport/bearer).
        let reconcile_target = target.clone();
        let reconcile = blocking(move || {
            let home = &reconcile_target.home;
            let store = reconcile_target
                .identity_store()
                .map_err(|_| VaultBrokerError::KeychainUnavailable)?;
            let device = device_id(home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
            let identity = keyferryx_core::identity::load_for_broker(store.as_ref(), device)
                .map_err(|_| VaultBrokerError::Unavailable)?;
            match super::joiner::reconcile_pending_join_recovery_startup(home, &identity) {
                Ok(_) => Ok(()),
                Err(_) => Err(VaultBrokerError::Unavailable),
            }
        })
        .await;
        if let Err(error) = reconcile {
            tracing::warn!(
                ?error,
                "Vault startup join recovery failed; continuing broker startup"
            );
        }
        let status = VaultBrokerStatus {
            ready: true,
            code: None,
            writer_epoch: broker.writer_epoch(),
        };
        let surface = serve_agent_surface(
            Arc::clone(&broker),
            target.runtime.clone(),
            target.peer_gate.clone(),
        );
        match surface.await {
            Ok(tasks) => Self {
                broker: Some(broker),
                tasks: Some(tasks),
                status,
                target,
            },
            Err(error) => {
                if let Err(shutdown_error) = blocking_async(move || async move {
                    broker
                        .shutdown()
                        .await
                        .map_err(|_| VaultBrokerError::Unavailable)
                })
                .await
                {
                    tracing::warn!(
                        ?shutdown_error,
                        "Vault broker shutdown failed after a bind error"
                    );
                }
                Self::degraded(target, error)
            }
        }
    }

    fn degraded(target: RestartTarget, error: VaultBrokerError) -> Self {
        Self {
            broker: None,
            tasks: None,
            status: VaultBrokerStatus {
                ready: false,
                code: Some(error.status_code()),
                writer_epoch: 0,
            },
            target,
        }
    }

    /// Current readiness. The capability is advertised only while this is true.
    #[must_use]
    pub fn status(&self) -> VaultBrokerStatus {
        self.status.clone()
    }

    /// Live broker, for owner operations.
    #[must_use]
    pub fn broker(&self) -> Option<&Arc<Broker>> {
        self.broker.as_ref()
    }

    /// Broker home used by this generation.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.target.home
    }

    /// Presence confirmation boundary owned by this broker generation.
    #[must_use]
    pub fn presence(&self) -> Arc<dyn Presence> {
        Arc::clone(&self.target.presence)
    }

    fn restart_target(&self) -> RestartTarget {
        self.target.clone()
    }

    /// Drain in-flight requests, flush leases and audit, release `broker.lock`. Idempotent.
    pub async fn stop(&mut self) -> Result<(), VaultBrokerError> {
        self.drain_for_handover().await
    }

    /// [`Self::stop`] with an explicit bound on the listener join, so a test can prove the bound
    /// without waiting out a real presence prompt.
    ///
    /// The order matters. `Broker::shutdown` is awaited to completion first: it is bounded
    /// internally (`DRAIN_TIMEOUT`) and it is what drops the writer guard, so a successor can take
    /// `broker.lock` no matter how the join below ends. Only the listener `JoinSet` join is
    /// bounded, because that is the step a presence prompt can hold for
    /// `DEFAULT_PRESENCE_TIMEOUT` (120 s). The abandoned work is logged rather than hidden.
    async fn drain_for_handover_within(&mut self, bound: Duration) -> Result<(), VaultBrokerError> {
        let tasks = self.tasks.take();
        let broker = self.broker.take();
        // Mark stopped before draining so callers stop treating this host as ready even if
        // the flush below fails.
        self.mark_stopped();
        if let Some(broker) = broker {
            // `Broker::shutdown` flips the watch (closing idle connections), waits up to
            // `DRAIN_TIMEOUT` (5s) for in-flight requests, records `BrokerStopped`, syncs the
            // lease epoch anchor, and drops `WriterGuard`. Do not wrap in an outer timeout
            // that would abort this task before the guard drops.
            blocking_async(move || async move {
                broker
                    .shutdown()
                    .await
                    .map_err(|_| VaultBrokerError::Unavailable)
            })
            .await?;
        }
        // Only now join the listener tasks. A connection task serving an owner request can sit
        // in a presence prompt far longer than a handover can wait, so the join is bounded and
        // the remaining tasks are abandoned (the successor already owns `broker.lock`).
        if let Some(tasks) = tasks {
            if tokio::time::timeout(bound, keyferryx_core::service::stop_all(tasks))
                .await
                .is_err()
            {
                tracing::warn!(
                    timeout_ms = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX),
                    "Vault broker listener join exceeded its bound; abandoning in-flight work so \
                     handover proceeds"
                );
            }
        }
        Ok(())
    }

    /// Stops accepting new agent requests, drains in-flight requests bounded by
    /// `keyferryx_core::service::broker::DRAIN_TIMEOUT` (5s), flushes leases and audit, and
    /// drops `WriterGuard` so a successor can acquire `broker.lock`. Idempotent.
    pub async fn drain_for_handover(&mut self) -> Result<(), VaultBrokerError> {
        self.drain_for_handover_within(BROKER_DRAIN_TIMEOUT).await
    }

    fn mark_stopped(&mut self) {
        self.status.ready = false;
        self.status.code = Some(VaultBrokerErrorCode::BrokerUnavailable);
    }
}

/// Reads the principals a predecessor could not revoke. A missing file is an empty list and an
/// unreadable one is reported as empty rather than blocking the broker start: a stale list can only
/// delay a revocation, while a refused start would deny every pane its vault access.
fn read_pending_revocations(path: &Path) -> Vec<String> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Vec<String>>(&bytes) {
            Ok(principals) => principals,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "Pending session revocations were unreadable");
                Vec::new()
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "Pending session revocations were unreadable");
            Vec::new()
        }
    }
}

static PENDING_REVOCATION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Publishes the pending list the way the broker publishes its own state: staged, fsynced and
/// renamed, so a successor never reads a half-written document and never sees a shrunken one.
fn write_pending_revocations(home: &Path, principals: &[String]) -> std::io::Result<()> {
    use std::io::Write as _;

    std::fs::create_dir_all(home)?;
    let path = home.join(PENDING_REVOCATIONS_FILE);
    let json = serde_json::to_vec_pretty(principals).map_err(std::io::Error::other)?;
    let seq = PENDING_REVOCATION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staged = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&staged)?;
    file.write_all(&json)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&staged, &path)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Binds the agent surface at `runtime/vault-agent.sock` and serves it until the broker stops.
#[cfg(unix)]
async fn serve_agent_surface(
    broker: Arc<Broker>,
    runtime: PathBuf,
    peer_gate: Option<Arc<dyn PeerGate>>,
) -> Result<JoinSet<()>, VaultBrokerError> {
    use keyferryx_core::service::transport::{Accepted, Endpoint as _, UnixEndpoint};

    let path = runtime.join(VAULT_AGENT_SOCKET_FILE);
    // `UnixEndpoint::bind` removes a stale socket; binding the listener sets 0600 on the new one.
    let listener = blocking_async(move || async move {
        UnixEndpoint::bind(path, true)
            .and_then(|endpoint| endpoint.bind())
            .map_err(|error| {
                tracing::warn!(%error, "Vault agent socket could not be prepared");
                VaultBrokerError::Unavailable
            })
    })
    .await?;
    let mut tasks = JoinSet::new();
    let mut shutdown = broker.shutdown_signal();
    tasks.spawn(ferryx_foundation::task::boxed(async move {
        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                accepted = listener.accept() => {
                    let Ok(Accepted::Agent(stream)) = accepted else { break };
                    let broker = Arc::clone(&broker);
                    let peer_gate = peer_gate.clone();
                    ferryx_foundation::task::spawn(async move {
                        if let Err(error) = serve_unix_peer(broker, stream, peer_gate).await {
                            tracing::warn!(%error, "Vault agent connection failed");
                        }
                    });
                }
            }
        }
    }));
    Ok(tasks)
}

/// The broker's own unix connection loop, with the gate in front of every frame.
#[cfg(unix)]
async fn serve_unix_peer(
    broker: Arc<Broker>,
    stream: tokio::net::UnixStream,
    peer_gate: Option<Arc<dyn PeerGate>>,
) -> std::io::Result<()> {
    use keyferryx_core::service::transport::{
        current_uid, read_frame, verify_unix_peer, MAX_FRAME_BYTES,
    };
    use std::os::fd::AsRawFd as _;
    use tokio::io::{AsyncWriteExt as _, BufReader};

    verify_unix_peer(&stream, current_uid())?;
    let peer = match peer_gate {
        Some(gate) => {
            // The descriptor stays open: `stream` outlives the awaited task.
            let descriptor = stream.as_raw_fd();
            let peer = ferryx_foundation::task::spawn_blocking(move || {
                Arc::<dyn GatedPeer>::from(gate.accept(PeerConnection::Unix(descriptor)))
            })
            .await
            .map_err(std::io::Error::other)?;
            Some(peer)
        }
        None => None,
    };
    let mut shutdown = broker.shutdown_signal();
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut principal = Principal::Anonymous;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            frame = read_frame(&mut reader, MAX_FRAME_BYTES) => match frame {
                Ok(line) => line,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            },
        };
        let reply =
            crate::peer_gate::handle_line(&broker, &mut principal, &line, None, peer.as_ref())
                .await;
        let mut bytes = serde_json::to_vec(&reply).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        writer.write_all(&bytes).await?;
        writer.flush().await?;
    }
}

/// Hosts without unix sockets: a loopback listener that verifies the per-boot token before it
/// dispatches anything, because the filesystem gives no ownership boundary there.
#[cfg(not(unix))]
async fn serve_agent_surface(
    broker: Arc<Broker>,
    runtime: PathBuf,
    peer_gate: Option<Arc<dyn PeerGate>>,
) -> Result<JoinSet<()>, VaultBrokerError> {
    let bridge = blocking(move || {
        loopback::LoopbackAgent::bind(&runtime).map_err(|error| {
            tracing::warn!(%error, "Vault agent loopback endpoint could not be prepared");
            VaultBrokerError::Unavailable
        })
    })
    .await?;
    let mut tasks = JoinSet::new();
    let mut shutdown = broker.shutdown_signal();
    let serving = Arc::clone(&broker);
    tasks.spawn(ferryx_foundation::task::boxed(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                accepted = bridge.listener().accept() => {
                    let Ok((stream, from)) = accepted else { break };
                    let serving = Arc::clone(&serving);
                    let token = Arc::clone(bridge.token());
                    let peer_gate = peer_gate.clone();
                    ferryx_foundation::task::spawn(async move {
                        let peer = match (peer_gate, stream.local_addr()) {
                            (None, _) => None,
                            (Some(gate), Ok(listening)) => {
                                let connection = PeerConnection::Loopback { peer: from, listening };
                                match ferryx_foundation::task::spawn_blocking(move || {
                                    Arc::<dyn GatedPeer>::from(gate.accept(connection))
                                })
                                .await
                                {
                                    Ok(peer) => Some(peer),
                                    Err(error) => {
                                        tracing::warn!(%error, "Vault peer check failed");
                                        return;
                                    }
                                }
                            }
                            (Some(_), Err(error)) => {
                                tracing::warn!(%error, "Vault peer has no local address");
                                return;
                            }
                        };
                        loopback::serve(serving, stream, token, peer).await;
                    });
                }
            }
        }
    }));
    Ok(tasks)
}

/// One vault-off spawn in progress.
pub struct BarredSpawn(Arc<AtomicUsize>);

impl Drop for BarredSpawn {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Running daemon's broker slot. One slot per daemon generation; every consumer reads the same
/// status, so capability advertisement, `VaultStatusV1` and `VaultOwnerV1` never disagree.
pub struct VaultBrokerSlot {
    status: std::sync::Mutex<VaultBrokerStatus>,
    host: tokio::sync::Mutex<Option<VaultBrokerHost>>,
    target: std::sync::Mutex<Option<RestartTarget>>,
    revocations: std::sync::Mutex<JoinSet<()>>,
    /// Principals whose close-time revocation has not completed yet. A task removes its own entry
    /// on success, so whatever is still listed when the drain gives up is exactly what must be
    /// retried by the next generation.
    unflushed: std::sync::Mutex<Vec<String>>,
    /// Every principal a capability was minted for, for tests that prove none was.
    #[cfg(any(test, feature = "test-support"))]
    minted: std::sync::Mutex<Vec<String>>,
    peer_gate: std::sync::OnceLock<Arc<dyn PeerGate>>,
    /// Spawns of vault-off panes that are not yet recorded as such.
    barred_spawns: Arc<AtomicUsize>,
    /// A synchronous hook run on the same readiness transition that retries recorded broker
    /// revocations, after that retry and before readiness is advertised. `start_production` uses
    /// it to replay the keeper's durable vault-revocation queue on the same event, so a revocation
    /// that could not be handed off at startup does not wait for the next daemon generation.
    on_ready: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// Optional browser fill handler installed by the daemon. Remembered across restarts so a
    /// handover abort re-acquires the same capability. `None` preserves the pre-fill Unsupported
    /// behavior.
    browser_fill_handler:
        std::sync::Mutex<Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>>,
    /// Paired machine whose vault answers instead of this one, kept across broker restarts.
    holder: std::sync::Mutex<Option<Arc<dyn Holder>>>,
    /// Logins that machine approved for a tab here, until the app reads them.
    approved_fills: Arc<super::holder::ApprovedFills>,
    /// Phones waiting for the owner to accept them as approvers.
    approver_requests: std::sync::Mutex<ApproverRequests>,
    /// Where pending-approval changes go (the daemon's desktop event channel). Set once per
    /// daemon generation; without it the approval card only sees what it read at mount.
    approvals_sink: std::sync::OnceLock<ApprovalsSink>,
    /// Remote-attested approval coordinator (plan todo 13), wired once by the daemon.
    remote_approvals: std::sync::OnceLock<Arc<dyn RemoteApprovalBrokerHook>>,
}

/// Hook implemented by `RemoteApprovalService` so `VaultBrokerSlot` can mirror pending broker
/// approvals without depending on `ferryx-remote-gateway`.
pub trait RemoteApprovalBrokerHook: Send + Sync {
    fn sync_broker_approvals<'a>(
        &'a self,
        broker: &'a Arc<Broker>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
    fn clear_vault_approvals(&self);
}

/// Receives `(event name, payload)` for every change to the broker's pending approvals.
pub type ApprovalsSink = Arc<dyn Fn(&'static str, serde_json::Value) + Send + Sync>;

pub use ferryx_daemon_client::vault::approvals::VAULT_APPROVALS_EVENT;

impl Default for VaultBrokerSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl VaultBrokerSlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            status: std::sync::Mutex::new(VaultBrokerStatus::unavailable()),
            host: tokio::sync::Mutex::new(None),
            target: std::sync::Mutex::new(None),
            revocations: std::sync::Mutex::new(JoinSet::new()),
            unflushed: std::sync::Mutex::new(Vec::new()),
            #[cfg(any(test, feature = "test-support"))]
            minted: std::sync::Mutex::new(Vec::new()),
            peer_gate: std::sync::OnceLock::new(),
            barred_spawns: Arc::new(AtomicUsize::new(0)),
            on_ready: std::sync::OnceLock::new(),
            browser_fill_handler: std::sync::Mutex::new(None),
            holder: std::sync::Mutex::new(None),
            approved_fills: Arc::default(),
            approver_requests: std::sync::Mutex::new(ApproverRequests::default()),
            approvals_sink: std::sync::OnceLock::new(),
            remote_approvals: std::sync::OnceLock::new(),
        }
    }

    /// Clones the live broker handle when this slot owns the writer lock.
    pub async fn broker(&self) -> Option<Arc<Broker>> {
        self.host
            .lock()
            .await
            .as_ref()
            .and_then(|host| host.broker().cloned())
    }

    /// Non-blocking attempt to clone the live broker handle when the host mutex is uncontended.
    #[must_use]
    pub fn try_broker(&self) -> Option<Arc<Broker>> {
        self.host
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|host| host.broker().cloned()))
    }
    /// Records a broker that is not serving, with the reason it is not.
    ///
    /// Any live local host is drained first so its writer lock is released rather than dropped:
    /// after this call nothing serves the agent socket. The recorded status is never ready.
    pub async fn publish_unavailable(&self, status: VaultBrokerStatus) {
        self.drain_for_handover().await;
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = VaultBrokerStatus {
            ready: false,
            ..status
        };
    }

    /// Sets or clears the machine whose vault answers this machine's agents.
    pub async fn set_holder(&self, holder: Option<Arc<dyn Holder>>) {
        *self
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = holder.clone();
        if let Some(broker) = self.broker().await {
            broker.set_holder(holder);
        }
    }

    /// Whether this machine uses another machine's vault. Such a machine keeps no copy of the
    /// owner's items, so it takes no part in vault sync.
    #[must_use]
    pub fn has_holder(&self) -> bool {
        self.holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Installs the readiness hook. It fires once per ready publish, on the publish path and
    /// before readiness is visible. Later calls are ignored so one daemon generation keeps one
    /// owner for the handoff.
    pub fn set_on_ready(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.on_ready.set(hook);
    }

    /// Installs the sink pending-approval changes are pushed to. Later calls are ignored.
    pub fn set_approvals_sink(&self, sink: ApprovalsSink) {
        let _ = self.approvals_sink.set(sink);
    }

    /// Installs the remote-attested approval service for this daemon generation. Later calls are
    /// ignored.
    pub fn set_remote_approvals(&self, service: Arc<dyn RemoteApprovalBrokerHook>) {
        let _ = self.remote_approvals.set(service);
    }

    /// Remote-attested approval service installed on this slot, if any.
    #[must_use]
    pub fn remote_approvals(&self) -> Option<Arc<dyn RemoteApprovalBrokerHook>> {
        self.remote_approvals.get().cloned()
    }

    /// Loads this vault slot's local device identity on a blocking worker using its configured
    /// identity store (platform keystore in production, injected `MemoryStore` in tests).
    pub async fn load_identity_async(
        &self,
    ) -> Result<keyferryx_core::identity::Identity, VaultBrokerError> {
        let target = self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or(VaultBrokerError::Unavailable)?;
        blocking(move || {
            let store = target
                .identity_store()
                .map_err(|_| VaultBrokerError::KeychainUnavailable)?;
            let device =
                device_id(&target.home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
            keyferryx_core::identity::load_for_broker(store.as_ref(), device)
                .map_err(|_| VaultBrokerError::KeychainUnavailable)
        })
        .await
    }

    /// Pushes the broker's pending approvals to the sink now and on every change, until the
    /// broker is dropped. The task holds the broker weakly so it never keeps a drained
    /// generation's broker (and its writer lock) alive.
    fn relay_approvals(&self, broker: &Arc<Broker>) {
        let sink = self.approvals_sink.get().cloned();
        let remote_approvals = self.remote_approvals.get().cloned();
        if sink.is_none() && remote_approvals.is_none() {
            return;
        }
        let mut changes = broker.subscribe_approvals();
        let broker = Arc::downgrade(broker);
        ferryx_foundation::task::spawn(async move {
            loop {
                let Some(live) = broker.upgrade() else { break };
                if let Some(remote) = remote_approvals.as_ref() {
                    remote.sync_broker_approvals(&live).await;
                }
                if let Some(sink) = sink.as_ref() {
                    match live.owner_approvals_list() {
                        Ok(list) => match serde_json::to_value(list) {
                            Ok(payload) => sink(VAULT_APPROVALS_EVENT, payload),
                            Err(error) => {
                                tracing::warn!(%error, "Vault approvals did not serialize")
                            }
                        },
                        Err(error) => tracing::warn!(?error, "Vault approvals could not be listed"),
                    }
                }
                drop(live);
                if changes.changed().await.is_err() {
                    break;
                }
            }
            // The broker is gone (drain or handover): nothing it listed can be decided any more.
            if let Some(remote) = remote_approvals.as_ref() {
                remote.clear_vault_approvals();
            }
            if let Some(sink) = sink.as_ref() {
                sink(VAULT_APPROVALS_EVENT, serde_json::Value::Array(Vec::new()));
            }
        });
    }

    /// Readiness without waiting on a running owner operation.
    #[must_use]
    pub fn status(&self) -> VaultBrokerStatus {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether the broker holds its writer lock right now.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.status().ready
    }

    /// Whether this slot has ever been started or published with a broker home, so an abort can
    /// restart it even after `drain_for_handover` / `stop` cleared the live host.
    #[must_use]
    pub fn has_restart_target(&self) -> bool {
        self.target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Vault home directory of the live/last broker target, without blocking on an async lock.
    #[must_use]
    pub fn home(&self) -> Option<PathBuf> {
        self.target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|target| target.home.clone())
    }

    /// Presence boundary owned by the live/last broker target (falls back to `broker_presence()`).
    #[must_use]
    pub fn presence(&self) -> Arc<dyn Presence> {
        self.target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|target| Arc::clone(&target.presence))
            .unwrap_or_else(super::broker_presence)
    }

    /// Starts the broker in `home` and publishes its state. A failed start is recorded, not
    /// returned: the daemon keeps serving every other surface.
    pub async fn start(&self, home: PathBuf) {
        self.start_with_browser_fill(home, self.browser_fill_handler())
            .await;
    }

    /// Gates every broker started from now on. The daemon installs it before the first start.
    pub fn set_peer_gate(&self, peer_gate: Arc<dyn PeerGate>) {
        if self.peer_gate.set(peer_gate).is_err() {
            tracing::warn!("The vault peer gate was already installed");
        }
    }

    /// Held while a vault-off pane is being spawned and recorded.
    pub fn begin_barred_spawn(&self) -> BarredSpawn {
        self.barred_spawns.fetch_add(1, Ordering::SeqCst);
        BarredSpawn(Arc::clone(&self.barred_spawns))
    }

    /// Read by the gate: while nonzero, a process of this daemon that no pane accounts for
    /// yet may belong to a vault-off pane.
    pub fn barred_spawns(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.barred_spawns)
    }

    fn browser_fill_handler(&self) -> Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>> {
        self.browser_fill_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn approved_fills(&self) -> &super::holder::ApprovedFills {
        &self.approved_fills
    }

    /// Installs or clears the browser fill handler used by future starts/restarts. This does not
    /// mutate an already-running broker; callers that need the capability active now must
    /// start/restart with the handler installed before the broker publishes readiness.
    pub fn set_browser_fill_handler(
        &self,
        browser_fill_handler: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
    ) {
        *self
            .browser_fill_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = browser_fill_handler;
    }

    /// Like [`Self::start`], but installs an optional browser fill handler before the broker is
    /// published. The handler is remembered in the slot's restart target and slot so a handover
    /// abort re-acquires the same capability. A handler installation failure degrades the start
    /// the same way any other broker bind/start failure does: no panic, not ready.
    pub async fn start_with_browser_fill(
        &self,
        home: PathBuf,
        browser_fill_handler: Option<Arc<dyn keyferryx_core::service::BrowserFillHandler>>,
    ) {
        *self
            .browser_fill_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = browser_fill_handler.clone();
        let host =
            VaultBrokerHost::start_gated(home, browser_fill_handler, self.peer_gate.get().cloned())
                .await;
        self.publish(host).await;
    }

    pub async fn publish(&self, host: VaultBrokerHost) {
        let status = host.status();
        let target = host.restart_target();
        let handler = target.browser_fill_handler.clone();
        let home = target.home.clone();
        if status.ready {
            tracing::info!(
                writer_epoch = status.writer_epoch,
                "Vault broker acquired the writer lock"
            );
        } else {
            tracing::warn!(
                code = ?status.code,
                "Vault broker did not start; the daemon keeps running"
            );
        }
        *self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(target);
        *self
            .browser_fill_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = handler;
        if let Some(broker) = host.broker() {
            broker.set_holder(
                self.holder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            );
        }
        *self.host.lock().await = status.ready.then_some(host);
        if let Some(broker) = self.broker().await {
            self.relay_approvals(&broker);
        }
        // Readiness is advertised only after the revocations this generation inherited have been
        // retried for as long as the startup budget allows. Otherwise a client released by the
        // readiness signal could spawn a pane whose capability outlives a revocation that was
        // still pending when the broker became ready.
        if status.ready {
            self.retry_recorded_revocations(&home).await;
            if let Some(hook) = self.on_ready.get() {
                hook();
            }
        }
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }

    /// Stops the broker, releasing the writer lock for a successor. Idempotent.
    pub async fn stop(&self) {
        self.drain_for_handover().await;
    }

    /// Drains the broker for handover commit or shutdown: clears readiness immediately so
    /// `vaultBrokerV1` stops advertising, stops accepting new agent requests, drains in-flight
    /// requests bounded at `DRAIN_TIMEOUT` (5s), flushes leases and audit, and drops
    /// `WriterGuard`. Idempotent.
    pub async fn drain_for_handover(&self) {
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = VaultBrokerStatus::unavailable();
        let host = self.host.lock().await.take();
        if let Some(mut host) = host {
            if let Err(error) = host.drain_for_handover().await {
                tracing::warn!(?error, "Vault broker did not drain cleanly");
            }
        }
    }

    /// Records `principal` in the pending list *before* any broker request is made, and publishes
    /// that list to disk.
    ///
    /// The write is what makes an enqueued revocation survive this process: an in-memory list is
    /// lost on a crash, and the caller that trusted it would have dropped its own durable record of
    /// a still-live capability. Returns whether the list reached disk, which is the only answer a
    /// caller may treat as "this revocation will not be forgotten".
    pub fn enqueue_pending_revocation(&self, principal: &str) -> bool {
        // The list lock is held across the write, and always taken before `target`, so two panes
        // dying at once cannot each publish a list that erases the other's entry. The entry is
        // only added to memory after the write lands, so a failed write leaves no phantom.
        let mut unflushed = self
            .unflushed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let home = self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|target| target.home.clone());
        let Some(home) = home else {
            tracing::warn!(
                principal,
                "Session revocation cannot be recorded: this slot has no broker home"
            );
            return false;
        };
        // Union with what the file already names, so a generation that only knows about one
        // principal cannot erase another's entry from the record its successor replays.
        let mut next = unflushed.clone();
        for on_disk in read_pending_revocations(&home.join(PENDING_REVOCATIONS_FILE)) {
            if !next.iter().any(|held| held == &on_disk) {
                next.push(on_disk);
            }
        }
        let already_held = next.iter().any(|held| held == principal);
        if !already_held {
            next.push(principal.to_owned());
        }
        let written = match write_pending_revocations(&home, &next) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(principal, %error, "Session revocation could not be recorded durably");
                false
            }
        };
        if written && !already_held {
            unflushed.push(principal.to_owned());
        }
        written
    }

    /// Drops a confirmed revocation from the pending list and republishes it.
    ///
    /// Only this method shrinks the file, so the list on disk always names exactly the revocations
    /// no broker has confirmed -- which is what the successor replays.
    fn confirm_pending_revocation(&self, principal: &str) {
        // Same lock order as the enqueue: list first, then target.
        let mut unflushed = self
            .unflushed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = unflushed.len();
        unflushed.retain(|pending| pending != principal);
        if unflushed.len() == held {
            // A drain already handed this list to the successor, or another task confirmed it
            // first. Rewriting here would publish a list missing entries this task never owned.
            return;
        }
        let pending = unflushed.clone();
        let home = self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|target| target.home.clone());
        let Some(home) = home else { return };
        let outcome = if pending.is_empty() {
            match std::fs::remove_file(home.join(PENDING_REVOCATIONS_FILE)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        } else {
            write_pending_revocations(&home, &pending)
        };
        if let Err(error) = outcome {
            tracing::warn!(principal, %error, "Confirmed revocation could not be removed from the record");
        }
    }

    /// Spawns one close-time revocation and tracks it, so shutdown and handover can drain it
    /// before the broker writer lock is released. Only the principal is required: both
    /// `revoke_own` and `session.revoke` are keyed by principal.
    ///
    /// Returns whether the revocation was recorded durably. `false` means the caller must keep its
    /// own record: nothing on disk names this capability, so a crash now would lose it.
    #[must_use]
    pub fn spawn_revocation(
        self: &Arc<Self>,
        principal: String,
        capability: String,
        session_id: String,
    ) -> bool {
        if !self.enqueue_pending_revocation(&principal) {
            return false;
        }
        self.spawn_tracked_revocation(principal, capability, session_id);
        true
    }

    /// Spawns the broker round trip for a principal already recorded by
    /// [`Self::enqueue_pending_revocation`], and confirms it on success.
    ///
    /// Split from [`Self::spawn_revocation`] so a caller on a thread with no reactor can perform
    /// the durable write itself and still hand the round trip to a reactor it captured earlier.
    pub fn spawn_tracked_revocation(
        self: &Arc<Self>,
        principal: String,
        capability: String,
        session_id: String,
    ) {
        let slot = Arc::clone(self);
        self.revocations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spawn(ferryx_foundation::task::boxed(async move {
                if slot
                    .revoke_session_capability(&principal, &capability)
                    .await
                {
                    slot.confirm_pending_revocation(&principal);
                }
                tracing::debug!(session_id, "Session vault capability revoked on exit");
            }));
    }

    /// Bounds the close-time revocation flush. A revocation still running when the broker stops
    /// cannot write its audit or lease state, so callers drain here first; a stuck host is
    /// reported and abandoned rather than holding shutdown open.
    pub async fn drain_revocations(&self) {
        let mut tasks = std::mem::take(
            &mut *self
                .revocations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let deadline = tokio::time::Instant::now() + REVOCATION_DRAIN_TIMEOUT;
        let mut abandoned = false;
        while !tasks.is_empty() {
            match tokio::time::timeout_at(deadline, tasks.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(error))) => tracing::warn!(%error, "Session revocation task failed"),
                Ok(None) => break,
                Err(_) => {
                    tracing::warn!(
                        remaining = tasks.len(),
                        "Session revocations did not flush before broker stop"
                    );
                    abandoned = true;
                    break;
                }
            }
        }
        drop(tasks);
        // Persist whatever is still outstanding - abandoned tasks and failed ones alike - so the
        // successor retries it. Dropping them silently is what left a closed pane's capability
        // live in the broker map for the next generation to honor.
        self.persist_unflushed_revocations(abandoned);
    }

    /// Writes the principals still awaiting revocation into the broker home.
    ///
    /// Nothing is written when every revocation completed, so the common shutdown leaves no file
    /// behind. A write failure is reported and swallowed: shutdown cannot undo it, and the broker
    /// store is unchanged either way.
    fn persist_unflushed_revocations(&self, abandoned: bool) {
        // Held across the write, in the same order as the enqueue: an entry added between reading
        // and writing this list would otherwise be dropped from the file the successor replays.
        let mut unflushed = self
            .unflushed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending: Vec<String> = unflushed.clone();
        if pending.is_empty() {
            return;
        }
        let home = self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|target| target.home.clone());
        let Some(home) = home else {
            tracing::warn!(
                pending = pending.len(),
                "Session revocations are outstanding but this slot has no broker home to record them in"
            );
            return;
        };
        if let Err(error) = write_pending_revocations(&home, &pending) {
            tracing::warn!(%error, "Session revocations could not be recorded for the successor");
            return;
        }
        // The list is now the successor's record, so this generation must not write it again as
        // if the work were still its own.
        unflushed.clear();
        tracing::warn!(
            pending = pending.len(),
            abandoned,
            "Session revocations recorded for the successor generation"
        );
    }

    /// Retries every revocation this slot recorded but never confirmed: the ones a predecessor left
    /// in `<home>`, and the ones an earlier attempt in this process could not complete.
    ///
    /// This runs inside `publish`, which is the single point where readiness becomes true, and it
    /// finishes before readiness is advertised. That ordering is the point: a caller released by
    /// the readiness signal must not be able to spawn a pane whose capability outlives the
    /// revocation that was supposed to precede it, so the retry cannot be moved into a task that
    /// runs beside startup.
    ///
    /// Each entry is bounded by the drain budget, so one unresponsive revocation cannot hold
    /// startup open. An entry that is not confirmed stays recorded for the next transition, and
    /// revocation is idempotent and keyed by principal, so retrying landed work does nothing.
    async fn retry_recorded_revocations(&self, home: &Path) {
        let read = home.join(PENDING_REVOCATIONS_FILE);
        let recorded =
            match ferryx_foundation::task::spawn_blocking(move || read_pending_revocations(&read))
                .await
            {
                Ok(principals) => principals,
                Err(error) => {
                    tracing::warn!(%error, "Pending session revocations could not be read");
                    Vec::new()
                }
            };
        // The union of the file and this process's own list. Adopting before retrying keeps a
        // revocation a live pane enqueued meanwhile from being erased by a later write that only
        // knew the file's entries, and retrying the process's own entries is what makes a failed
        // attempt here recoverable without waiting for the next daemon generation.
        let pending: Vec<String> = {
            let mut unflushed = self
                .unflushed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for principal in recorded {
                if !unflushed.iter().any(|held| held == &principal) {
                    unflushed.push(principal);
                }
            }
            unflushed.clone()
        };
        if pending.is_empty() {
            return;
        }
        tracing::warn!(
            pending = pending.len(),
            "Retrying session revocations recorded by an earlier generation"
        );
        // One budget for the whole pass, not one per principal: this runs before readiness is
        // observable, so a backlog of dead panes must not each add their own wait to startup. What
        // the budget does not reach stays recorded for the next transition.
        let deadline = tokio::time::Instant::now() + REVOCATION_DRAIN_TIMEOUT;
        for principal in pending {
            let outcome =
                tokio::time::timeout_at(deadline, self.revoke_session_capability(&principal, ""))
                    .await;
            match outcome {
                Ok(true) => self.confirm_pending_revocation(&principal),
                Ok(false) => tracing::warn!(
                    principal,
                    "A recorded session revocation did not reach the broker; it stays recorded"
                ),
                Err(_) => {
                    tracing::warn!(
                        principal,
                        "Session revocations missed the startup budget; the rest stay recorded"
                    );
                    break;
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn spawn_revocation_task_for_test(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.revocations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spawn(task);
    }

    /// Runs one presence-gated owner operation. Refuses with `BROKER_UNAVAILABLE` while no
    /// broker holds the writer lock, so a client retries rather than acting unowned.
    pub async fn owner(&self, id: String, op: serde_json::Value) -> super::owner_ipc::OwnerResult {
        self.owner_with_paired_hosts(id, op, None).await
    }

    /// Enrolls a device that joined over an authenticated machine channel. Only the remote
    /// gateway's `Control`-gated join route calls this; it is not an owner-socket method.
    pub async fn auto_enroll_paired_device(
        &self,
        join: super::device_sync::VaultDeviceJoinV1,
    ) -> super::owner_ipc::OwnerResult {
        let broker = {
            let guard = self.host.lock().await;
            let host = guard.as_ref().ok_or(VaultBrokerError::Unavailable)?;
            Arc::clone(host.broker().ok_or(VaultBrokerError::Unavailable)?)
        };
        let result =
            blocking(move || super::owner_ipc::auto_enroll_paired_device(&broker, &join)).await;
        if result.is_ok() {
            super::auto_sync::local_change();
        }
        result
    }

    /// Exports this vault's portable owner policy as one signed, age-sealed record.
    ///
    /// Internal sync surface used by direct paired-host exchange (`GET /api/v1/vault/policy`);
    /// never exposes local-only rules, internal cloud rules, leases, or audit logs.
    pub async fn export_sealed_policy(
        &self,
    ) -> Result<
        Option<super::account_mailbox_state::SealedVaultPolicyRecord>,
        super::policy_sync::PolicySyncError,
    > {
        let broker = self
            .broker()
            .await
            .ok_or(super::policy_sync::PolicySyncError::BrokerUnavailable)?;
        ferryx_foundation::task::spawn_blocking(move || {
            let home = broker.home();
            let identity = super::owner_ipc::load_identity(home)
                .map_err(|_| super::policy_sync::PolicySyncError::BrokerUnavailable)?;
            let _lock = super::store_lock::acquire(home)
                .map_err(|e| super::policy_sync::PolicySyncError::Storage(e.to_string()))?;
            let store = super::device_sync::open_authorized_store(home, &identity)
                .map_err(|e| super::policy_sync::PolicySyncError::Storage(e.to_string()))?;
            super::policy_sync::export_sealed_policy(home, &store, &identity)
        })
        .await
        .map_err(|_| super::policy_sync::PolicySyncError::BrokerUnavailable)?
    }

    /// Verifies, merges, and applies a peer-signed sealed policy record through
    /// [`Broker::apply_synced_policy`].
    ///
    /// Deliberately NOT reachable through `VaultOwnerV1` / `dispatch_owner` or agent sockets:
    /// only the authenticated paired-host `Control` route and `auto_sync` invoke this.
    pub async fn apply_sealed_policy(
        &self,
        sealed: super::account_mailbox_state::SealedVaultPolicyRecord,
    ) -> Result<super::policy_sync::PolicySyncOutcome, super::policy_sync::PolicySyncError> {
        let broker = self
            .broker()
            .await
            .ok_or(super::policy_sync::PolicySyncError::BrokerUnavailable)?;
        ferryx_foundation::task::spawn_blocking(move || {
            let home = broker.home();
            let identity = super::owner_ipc::load_identity(home)
                .map_err(|_| super::policy_sync::PolicySyncError::BrokerUnavailable)?;
            let _lock = super::store_lock::acquire(home)
                .map_err(|e| super::policy_sync::PolicySyncError::Storage(e.to_string()))?;
            let store = super::device_sync::open_authorized_store(home, &identity)
                .map_err(|e| super::policy_sync::PolicySyncError::Storage(e.to_string()))?;
            super::policy_sync::apply_sealed_policy_with_broker(
                home, &store, &identity, &broker, &sealed,
            )
        })
        .await
        .map_err(|_| super::policy_sync::PolicySyncError::BrokerUnavailable)?
    }

    /// Runs one presence-gated owner operation with access to the daemon's paired-host service.
    ///
    /// The paired-host service is only needed by daemon-proxied join methods; other owner
    /// operations ignore it. The bearer/token used by the proxied transport stays inside the
    /// daemon process and must never be forwarded to renderer IPC callers.
    pub async fn owner_with_paired_hosts(
        &self,
        id: String,
        op: serde_json::Value,
        paired_hosts: Option<ferryx_paired_host_runtime::service::PairedHostService>,
    ) -> super::owner_ipc::OwnerResult {
        if let Some(result) = super::owner_ipc::try_dispatch_mcp(&op).await {
            return result;
        }
        if let Some(result) = self.holder_op(&op, paired_hosts.as_ref()).await {
            return result;
        }
        if let Some(result) = self.approver_op(&op).await {
            return result;
        }
        let guard = self.host.lock().await;
        let host = guard.as_ref().ok_or(VaultBrokerError::Unavailable)?;
        let broker = Arc::clone(host.broker().ok_or(VaultBrokerError::Unavailable)?);
        let presence = host.presence();
        drop(guard);
        let result = blocking_async(move || {
            let broker = Arc::clone(&broker);
            async move {
                super::owner_ipc::dispatch_with_presence(&broker, presence, id, op, paired_hosts)
                    .await
            }
        })
        .await;
        result
    }

    /// Records a phone that asks to answer approvals.
    ///
    /// # Errors
    /// Returns an invalid-argument error for a malformed request.
    pub fn request_approver(&self, request: ApproverRequest) -> Result<(), IpcError> {
        self.edit_approver_requests(|waiting| waiting.push(request))
    }

    fn edit_approver_requests<T>(&self, edit: impl FnOnce(&mut ApproverRequests) -> T) -> T {
        let (result, waiting) = {
            let mut waiting = self
                .approver_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = edit(&mut waiting);
            (result, waiting.to_value())
        };
        if let Some(sink) = self.approvals_sink.get() {
            sink(VAULT_APPROVER_REQUESTS_EVENT, waiting);
        }
        result
    }

    /// Answers `approver.requests`, `approver.accept` and `approver.dismiss`; `None` for every
    /// other method. The broker itself serves `approver.list` and `approver.remove`.
    async fn approver_op(&self, op: &serde_json::Value) -> Option<super::owner_ipc::OwnerResult> {
        let method = op.get("method").and_then(serde_json::Value::as_str)?;
        let waiting = || {
            self.approver_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if method == "approver.requests" {
            return Some(Ok(waiting().to_value()));
        }
        if !matches!(method, "approver.accept" | "approver.dismiss") {
            return None;
        }
        let id = op
            .pointer("/params/id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if method == "approver.accept" {
            let request = waiting().get(&id);
            let Some(request) = request else {
                return Some(Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    "that phone is no longer waiting",
                )
                .into()));
            };
            let Some(broker) = self.broker().await else {
                return Some(Err(VaultBrokerError::Unavailable.into()));
            };
            let accepted = blocking(move || super::approvers::accept(&broker, &request)).await;
            if accepted.is_err() {
                return Some(accepted);
            }
        }
        self.edit_approver_requests(|waiting| waiting.remove(&id));
        Some(Ok(serde_json::json!({ "ok": true })))
    }

    /// Answers `holder.get`, `holder.set` and the redemption of a fill the holder approved; `None`
    /// for everything else.
    ///
    /// Changing the holder needs no presence prompt: a headless machine could not show one, it
    /// can only name a machine the owner already paired, and it never exposes an item.
    async fn holder_op(
        &self,
        op: &serde_json::Value,
        paired_hosts: Option<&PairedHostService>,
    ) -> Option<super::owner_ipc::OwnerResult> {
        let method = op.get("method").and_then(serde_json::Value::as_str)?;
        if method == "lease.redeem_browser_fill" {
            let redeemed = self.approved_fills.redeem(op.get("params")?)?;
            return Some(redeemed.map_err(|error| {
                IpcError::new(IpcErrorCode::from_code_str(&error.code), error.message).into()
            }));
        }
        if !matches!(method, "holder.get" | "holder.set") {
            return None;
        }
        let home = self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or_else(vault_home, |target| target.home.clone());
        if method == "holder.set" {
            let host_id = op
                .pointer("/params/host_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            if let Err(error) = self.choose_holder(&home, host_id, paired_hosts).await {
                return Some(Err(error.into()));
            }
            // A server without a keystore gets its broker only once it has a holder.
            self.restart_after_abort().await;
        }
        Some(
            super::holder::status(&home, paired_hosts)
                .await
                .map_err(|error| IpcError::internal(error).into()),
        )
    }

    async fn choose_holder(
        &self,
        home: &Path,
        host_id: Option<String>,
        paired_hosts: Option<&PairedHostService>,
    ) -> Result<(), IpcError> {
        let holder = match &host_id {
            None => None,
            Some(host_id) => {
                let service = paired_hosts
                    .filter(|_| !host_id.is_empty())
                    .ok_or_else(|| {
                        IpcError::new(IpcErrorCode::InvalidArgument, "choose a paired machine")
                    })?;
                let hosts = service
                    .list()
                    .await
                    .map_err(|error| IpcError::internal(error.message))?;
                if !hosts.iter().any(|host| {
                    host.host_id == *host_id
                        && host.grant_scope
                            == ferryx_paired_host_runtime::inventory::GrantScope::Machine
                }) {
                    return Err(IpcError::new(
                        IpcErrorCode::from_code_str("HOST_UNAVAILABLE"),
                        "this machine is not paired with that machine",
                    ));
                }
                Some(super::holder::PairedHolder::new(
                    service.clone(),
                    host_id.clone(),
                    Arc::clone(&self.approved_fills),
                    self.browser_fill_handler(),
                ))
            }
        };
        let home = home.to_path_buf();
        ferryx_foundation::blocking::run_blocking(move || {
            std::fs::create_dir_all(&home).map_err(IpcError::internal)?;
            super::holder::save(&home, host_id.as_deref()).map_err(IpcError::internal)
        })
        .await?;
        self.set_holder(holder.map(|holder| Arc::new(holder) as Arc<dyn Holder>))
            .await;
        Ok(())
    }

    /// Applies the stored holder choice before the broker starts.
    ///
    /// An unreadable setting is not "no holder": the broker then refuses one-request operations
    /// instead of quietly using this machine's own vault.
    pub async fn restore_holder(&self, home: &Path, paired_hosts: &PairedHostService) {
        let path = home.to_path_buf();
        let stored = ferryx_foundation::blocking::run_blocking(move || {
            super::holder::load(&path).map_err(IpcError::internal)
        })
        .await;
        let host_id = match stored {
            Ok(None) => return,
            Ok(Some(host_id)) => host_id,
            Err(error) => {
                tracing::error!(%error, "The vault holder setting is unreadable");
                String::new()
            }
        };
        self.set_holder(Some(Arc::new(super::holder::PairedHolder::new(
            paired_hosts.clone(),
            host_id,
            Arc::clone(&self.approved_fills),
            self.browser_fill_handler(),
        ))))
        .await;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn minted_principals(&self) -> Vec<String> {
        self.minted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Mints a capability bound to one Ferryx session principal.
    ///
    /// The broker persists it in its store metadata, so it survives a daemon handover. Returns
    /// `None` when no broker owns this generation or when the mint failed; a pane then starts
    /// without vault credentials rather than with an unbound token.
    pub async fn mint_session_capability(&self, principal: &str) -> Option<String> {
        let broker = {
            let guard = self.host.lock().await;
            let host = guard.as_ref()?;
            Arc::clone(host.broker()?)
        };
        #[cfg(any(test, feature = "test-support"))]
        self.minted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(principal.to_owned());
        let owner = principal.to_owned();
        // The pinned keyferryx no longer serves `session.mint` over `dispatch_owner`, and the
        // capability registry is deliberately owner-only, so the in-process broker method is the
        // only way to mint. It runs on a blocking worker because it persists store metadata.
        blocking(move || {
            broker
                .owner_mint_session_capability(&owner)
                .map_err(|_| VaultBrokerError::Unavailable)
        })
        .await
        .ok()
    }

    /// Revokes one session capability and every lease issued to its principal.
    ///
    /// `owner_revoke` would prompt for presence on a normal pane exit, so lease revocation goes
    /// through the agent surface's `revoke_own`, which revokes by the principal named by the
    /// caller: a post-handover successor carrying no token passes an empty capability and still
    /// revokes exactly that principal's leases. Capability removal uses the broker's own
    /// non-presence revocation, also keyed by principal.
    /// Returns whether the revocation actually reached the broker. `false` means no broker owns
    /// this generation, or a step failed, so the caller must treat the capability as still live.
    pub async fn revoke_session_capability(&self, principal: &str, capability: &str) -> bool {
        let broker = {
            let guard = self.host.lock().await;
            let Some(host) = guard.as_ref() else {
                return false;
            };
            let Some(broker) = host.broker() else {
                return false;
            };
            Arc::clone(broker)
        };
        let owner = principal.to_owned();
        let token = capability.to_owned();
        let leases = blocking_async(move || async move {
            let mut bound = Principal::Agent {
                name: owner,
                capability: token,
            };
            let request = Envelope {
                id: "session-revoke-leases".to_owned(),
                method: "revoke_own".to_owned(),
                params: serde_json::json!({}),
            };
            keyferryx_core::service::agent::dispatch(&broker, &mut bound, &request, None)
                .await
                .map(|_| ())
                .map_err(|_| VaultBrokerError::Unavailable)
        })
        .await;
        let leases_revoked = if let Err(error) = leases {
            tracing::warn!(?error, "Session lease revocation failed");
            false
        } else {
            true
        };
        let owner = principal.to_owned();
        let broker = {
            let guard = self.host.lock().await;
            let Some(host) = guard.as_ref() else {
                return false;
            };
            let Some(broker) = host.broker() else {
                return false;
            };
            Arc::clone(broker)
        };
        let removed = blocking(move || {
            broker
                .owner_revoke_session_capability(&owner)
                .map_err(|_| VaultBrokerError::Unavailable)
        })
        .await;
        match removed {
            Ok(()) => leases_revoked,
            Err(error) => {
                tracing::warn!(?error, "Session capability revocation failed");
                false
            }
        }
    }

    /// Restarts the broker after an aborted handover, re-acquiring `broker.lock`, clearing any
    /// degraded status, and restoring `is_ready()` / `vaultBrokerV1`. No-op while already ready.
    pub async fn restart_after_abort(&self) {
        if self.is_ready() {
            return;
        }
        let target = self
            .target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let slot_handler = self
            .browser_fill_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let host = match target {
            Some(mut target) => {
                target.browser_fill_handler = target.browser_fill_handler.take().or(slot_handler);
                VaultBrokerHost::start_target(target, BROKER_ACQUIRE_TIMEOUT).await
            }
            None => {
                VaultBrokerHost::start_gated(
                    vault_home(),
                    slot_handler,
                    self.peer_gate.get().cloned(),
                )
                .await
            }
        };
        // `publish` retries what was recorded while this generation did not own the broker, so an
        // abort recovers the work here instead of waiting for a `start` that may never run again.
        self.publish(host).await;
    }
}

#[cfg(any(not(unix), test))]
mod loopback {
    //! Authenticated loopback agent surface for hosts without unix sockets.
    //!
    //! The pinned broker accepts a transport token in `hello` but its own TCP endpoint does not
    //! pass one, so this bridge verifies the token before dispatching a frame: possessing
    //! `vault-agent.port` is not enough to reach the vault.

    use std::io;
    use std::sync::Arc;

    use keyferryx_core::service::protocol::{Envelope, ErrorBody, Principal, Reply};
    use keyferryx_core::service::Broker;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use crate::peer_gate::{self, GatedPeer};

    use super::{VAULT_AGENT_PORT_FILE, VAULT_AGENT_TOKEN_FILE};

    pub struct LoopbackAgent {
        listener: TcpListener,
        token: Arc<str>,
    }

    impl LoopbackAgent {
        /// Binds loopback and publishes the port and this boot's token beside the daemon socket.
        pub fn bind(runtime: &std::path::Path) -> io::Result<Self> {
            let token: Arc<str> = Arc::from(uuid::Uuid::new_v4().simple().to_string());
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            let port = listener.local_addr()?.port();
            listener.set_nonblocking(true)?;
            let listener = TcpListener::from_std(listener)?;
            // Publish the credential first, matching the daemon transport precedent: a
            // reader must never see a port whose token still belongs to the previous boot.
            write_private(&runtime.join(VAULT_AGENT_TOKEN_FILE), token.as_bytes())?;
            write_private(
                &runtime.join(VAULT_AGENT_PORT_FILE),
                port.to_string().as_bytes(),
            )?;
            Ok(Self { listener, token })
        }

        pub const fn listener(&self) -> &TcpListener {
            &self.listener
        }

        pub fn token(&self) -> &Arc<str> {
            &self.token
        }
    }

    fn write_private(path: &std::path::Path, contents: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt as _;
                    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                    if meta.file_type().is_symlink()
                        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "vault agent token path is a reparse point",
                        ));
                    }
                }
                #[cfg(not(windows))]
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "vault agent token path is a symlink",
                    ));
                }
                std::fs::remove_file(path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(contents)?;
        file.flush()?;
        #[cfg(windows)]
        ferryx_foundation::private_file::private_file(path).map_err(io::Error::other)?;
        Ok(())
    }

    /// Serves one connection until the peer leaves.
    pub async fn serve(
        broker: Arc<Broker>,
        stream: tokio::net::TcpStream,
        token: Arc<str>,
        peer: Option<Arc<dyn GatedPeer>>,
    ) {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut principal = Principal::Anonymous;
        let mut authenticated = false;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let trimmed = line.trim_end();
            let reply = if authenticated {
                peer_gate::handle_line(
                    &broker,
                    &mut principal,
                    trimmed,
                    Some(&token),
                    peer.as_ref(),
                )
                .await
            } else if presents_token(trimmed, &token) {
                let reply = peer_gate::handle_line(
                    &broker,
                    &mut principal,
                    trimmed,
                    Some(&token),
                    peer.as_ref(),
                )
                .await;
                if reply.error.is_none() {
                    authenticated = true;
                }
                reply
            } else {
                Reply {
                    id: String::new(),
                    result: None,
                    error: Some(ErrorBody {
                        code: "UNAUTHORIZED".to_owned(),
                        message: "transport token required".to_owned(),
                        timeout: None,
                    }),
                }
            };
            let Ok(mut bytes) = serde_json::to_vec(&reply) else {
                break;
            };
            bytes.push(b'\n');
            if write_half.write_all(&bytes).await.is_err() {
                break;
            }
        }
    }

    fn presents_token(line: &str, token: &str) -> bool {
        let Ok(envelope) = serde_json::from_str::<Envelope>(line) else {
            return false;
        };
        envelope.method == "hello"
            && envelope
                .params
                .get("transport_token")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|presented| {
                    ferryx_foundation::util::constant_time_eq(
                        presented.as_bytes(),
                        token.as_bytes(),
                    )
                })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyferryx_core::presence::ScriptedPresence;
    use keyferryx_core::service::Reply;
    use std::time::SystemTime;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    const SOCKET_STEP: Duration = Duration::from_secs(5);

    fn envelope(id: &str, method: &str, params: serde_json::Value) -> String {
        serde_json::to_string(&Envelope {
            id: id.to_owned(),
            method: method.to_owned(),
            params,
        })
        .unwrap()
    }

    #[cfg(unix)]
    async fn socket_replies(path: &Path, lines: &[String]) -> Vec<Reply> {
        let stream = tokio::time::timeout(SOCKET_STEP, async {
            loop {
                match tokio::net::UnixStream::connect(path).await {
                    Ok(stream) => return stream,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) => panic!("connect vault agent socket: {error}"),
                }
            }
        })
        .await
        .expect("agent socket accepts within bound");
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        for line in lines {
            tokio::time::timeout(SOCKET_STEP, writer.write_all(line.as_bytes()))
                .await
                .expect("write within bound")
                .expect("write request");
            tokio::time::timeout(SOCKET_STEP, writer.write_all(b"\n"))
                .await
                .expect("write newline within bound")
                .expect("write newline");
            tokio::time::timeout(SOCKET_STEP, writer.flush())
                .await
                .expect("flush within bound")
                .expect("flush request");
        }
        let mut replies = Vec::new();
        for _ in lines {
            let mut line = String::new();
            tokio::time::timeout(SOCKET_STEP, reader.read_line(&mut line))
                .await
                .expect("reply within bound")
                .expect("read reply");
            replies.push(serde_json::from_str(&line).expect("parse reply"));
        }
        replies
    }

    fn result(reply: &Reply) -> &serde_json::Value {
        reply.result.as_ref().expect("expected result reply")
    }

    fn now_secs() -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap()
    }

    fn issue_principal_lease(
        principal: &str,
        home: &Path,
        store: &dyn keyferryx_core::identity::IdentityStore,
    ) -> uuid::Uuid {
        let device = device_id(home).unwrap();
        let identity = keyferryx_core::identity::load_for_broker(store, device).unwrap();
        let mut vault =
            keyferryx_core::store::Store::open(home, &identity, &[identity.recipient()]).unwrap();
        let mut leases = keyferryx_core::lease::open_anchored(home, &identity, &vault).unwrap();
        let now = now_secs();
        let lease = keyferryx_core::lease::Lease::new(keyferryx_core::lease::LeaseInput {
            lease_id: uuid::Uuid::new_v4(),
            item_id: uuid::Uuid::new_v4(),
            principal: principal.to_owned(),
            machine_id: keyferryx_core::service::broker::machine_id(),
            purpose: keyferryx_core::lease::Purpose::BrowserFill {
                origin: "https://example.test".to_owned(),
            },
            issued_at: now,
            expires_at: now + 3600,
            max_uses: 2,
            nonce: [7; 16],
        })
        .unwrap();
        keyferryx_core::lease::issue(&identity, &lease, &mut leases).unwrap();
        vault
            .set_meta(
                &format!("lease_meta:{}", lease.lease_id),
                &serde_json::to_vec(&serde_json::json!({
                    "principal": principal,
                    "expires_at": now + 3600,
                    "item_id": lease.item_id.to_string(),
                }))
                .unwrap(),
            )
            .unwrap();
        lease.lease_id
    }

    /// Each test gets its own home and runtime directory: the writer lock is per home and the
    /// agent socket is per runtime directory, so no test can disturb a live daemon or another
    /// test.
    fn isolated(name: &str) -> (PathBuf, PathBuf) {
        // The agent socket is bound at `<root>/runtime/vault-agent.sock`, and a unix socket path
        // is capped at 108 bytes on Linux (104 on macOS). Spelling the test name into the root
        // pushed the longer names past the cap under a CI `TMPDIR`, so the bind failed and the
        // broker came up `BROKER_UNAVAILABLE`. A short digest keeps every root unique per test,
        // process and thread at a fixed length.
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (name, std::process::id(), std::thread::current().id()).hash(&mut hasher);
        let root = std::env::temp_dir().join(format!("fxv-{:016x}", hasher.finish()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();
        (home, runtime)
    }

    fn scripted() -> Arc<dyn Presence> {
        Arc::new(ScriptedPresence::new(Vec::new()))
    }

    /// The Linux CI host has no Secret Service. The same opt-in keyferryx uses for its own
    /// identity tests keeps these filesystem-backed tests off the developer's OS keystore.
    fn allow_file_identity() {
        // Rust 1.89 marks `set_var` unsafe because concurrent readers are UB. This runs only
        // before the first broker of a single-threaded test starts, and CI also sets the same
        // variable for the whole process.
        #[cfg(target_os = "linux")]
        unsafe {
            std::env::set_var("KEYFERRYX_ALLOW_FILE_IDENTITY", "1");
        }
    }

    fn memory_identity() -> Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync> {
        Arc::new(keyferryx_core::identity::MemoryStore::default())
    }

    async fn start_with_identity(
        home: &Path,
        runtime: &Path,
        identity: Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
    ) -> VaultBrokerHost {
        VaultBrokerHost::start_in_with_identity(
            home.to_path_buf(),
            runtime.to_path_buf(),
            scripted(),
            Duration::ZERO,
            identity,
        )
        .await
    }

    async fn start(home: &Path, runtime: &Path) -> VaultBrokerHost {
        allow_file_identity();
        VaultBrokerHost::start_in(
            home.to_path_buf(),
            runtime.to_path_buf(),
            scripted(),
            Duration::ZERO,
        )
        .await
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn second_host_in_the_same_home_is_busy_and_the_first_is_untouched() {
        let (home, runtime) = isolated("busy");
        let mut first = start(&home, &runtime).await;
        assert!(first.status().ready, "{:?}", first.status());
        let epoch = first.status().writer_epoch;

        let (_, other_runtime) = isolated("busy-other");
        let second = start(&home, &other_runtime).await;
        assert_eq!(
            second.status(),
            VaultBrokerStatus {
                ready: false,
                code: Some(VaultBrokerErrorCode::BrokerBusy),
                writer_epoch: 0,
            }
        );
        assert!(first.status().ready, "the first host keeps serving");
        assert_eq!(first.status().writer_epoch, epoch);
        first.stop().await.unwrap();
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn restarting_the_host_increments_the_epoch_by_exactly_one() {
        let (home, runtime) = isolated("epoch");
        let mut first = start(&home, &runtime).await;
        let epoch = first.status().writer_epoch;
        first.stop().await.unwrap();

        let mut second = start(&home, &runtime).await;
        assert!(second.status().ready, "{:?}", second.status());
        assert_eq!(second.status().writer_epoch, epoch + 1);
        second.stop().await.unwrap();
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stop_bounds_the_listener_join_and_still_releases_the_lock() {
        allow_file_identity();
        let (home, runtime) = isolated("bounded-drain");
        let mut first = start(&home, &runtime).await;
        let epoch = first.status().writer_epoch;

        // A bound far below any presence prompt stands in for the 120 s case. The outer timeout is
        // only a hang guard: the claim under test is that the join is bounded and the writer lock
        // is released regardless of whether the join finished or was abandoned.
        tokio::time::timeout(
            Duration::from_secs(30),
            first.drain_for_handover_within(Duration::from_millis(1)),
        )
        .await
        .expect("stop must return, not wait out an unbounded drain")
        .unwrap();
        assert!(!first.status().ready);

        let mut successor = start(&home, &runtime).await;
        assert!(
            successor.status().ready,
            "the successor must acquire the lock the bound released: {:?}",
            successor.status()
        );
        assert_eq!(successor.status().writer_epoch, epoch + 1);
        successor.stop().await.unwrap();
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_successor_waits_for_a_predecessor_that_is_still_draining() {
        allow_file_identity();
        let (home, runtime) = isolated("wait");
        let mut first = start(&home, &runtime).await;
        let mut successor = Box::pin(VaultBrokerHost::start_in(
            home.clone(),
            runtime.clone(),
            scripted(),
            BROKER_ACQUIRE_TIMEOUT,
        ));
        // Not ready while the predecessor holds `broker.lock`; the acquisition retries.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), successor.as_mut())
                .await
                .is_err(),
            "a held writer lock must not be reported as an immediate failure"
        );
        first.stop().await.unwrap();
        let successor = successor.await;
        assert!(successor.status().ready, "{:?}", successor.status());
        let mut successor = successor;
        successor.stop().await.unwrap();
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn handover_increments_the_epoch_once_and_a_pre_handover_lease_still_verifies() {
        allow_file_identity();
        let (home, runtime) = isolated("handover");
        let predecessor = start(&home, &runtime).await;
        assert!(predecessor.status().ready);
        let epoch = predecessor.status().writer_epoch;

        // The identity and lease state live in the vault home, not in the broker process, so a
        // lease issued before handover must remain valid for the successor.
        let store = keyferryx_core::service::identity_store(&home).unwrap();
        let device = keyferryx_core::service::device_id(&home).unwrap();
        let identity = keyferryx_core::identity::load_for_broker(store.as_ref(), device).unwrap();
        let vault =
            keyferryx_core::store::Store::open(&home, &identity, &[identity.recipient()]).unwrap();
        let mut leases = keyferryx_core::lease::open_anchored(&home, &identity, &vault).unwrap();
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let lease = keyferryx_core::lease::Lease::new(keyferryx_core::lease::LeaseInput {
            lease_id: uuid::Uuid::new_v4(),
            item_id: uuid::Uuid::new_v4(),
            principal: "ferryx:handover-test".to_owned(),
            machine_id: keyferryx_core::service::broker::machine_id(),
            purpose: keyferryx_core::lease::Purpose::BrowserFill {
                origin: "https://example.test".to_owned(),
            },
            issued_at: now,
            expires_at: now + 3600,
            max_uses: 2,
            nonce: [7; 16],
        })
        .unwrap();
        let token = keyferryx_core::lease::issue(&identity, &lease, &mut leases).unwrap();
        drop(leases);
        drop(vault);

        let slot = VaultBrokerSlot::new();
        slot.publish(predecessor).await;
        slot.stop().await;
        let successor = start(&home, &runtime).await;
        assert!(successor.status().ready, "{:?}", successor.status());
        assert_eq!(successor.status().writer_epoch, epoch + 1);

        let vault =
            keyferryx_core::store::Store::open(&home, &identity, &[identity.recipient()]).unwrap();
        let mut leases = keyferryx_core::lease::open_anchored(&home, &identity, &vault).unwrap();
        keyferryx_core::lease::verify(
            &token,
            now,
            &keyferryx_core::service::broker::machine_id(),
            "ferryx:handover-test",
            &mut leases,
        )
        .expect("a lease issued before handover is usable after it");
        drop(leases);
        drop(vault);

        slot.publish(successor).await;
        let result = slot
            .owner(
                "audit-verify".to_owned(),
                serde_json::json!({ "method": "audit.verify", "params": {} }),
            )
            .await
            .unwrap();
        assert!(
            result["entries"].as_u64().unwrap_or(0) >= 2,
            "both writers must be in one audit chain: {result}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_capability_from_real_socket_mints_principal_and_rejects_forgery() {
        let (home, runtime) = isolated("session-capability");
        let host = start_with_identity(&home, &runtime, memory_identity()).await;
        assert!(host.status().ready, "{:?}", host.status());
        let slot = VaultBrokerSlot::new();
        slot.publish(host).await;
        assert!(slot.is_ready());
        let principal = super::super::session_principal(Some("ws-1"), "session-1");
        assert_eq!(principal, "ferryx:ws-1:session-1");
        let capability = slot.mint_session_capability(&principal).await.unwrap();
        assert!(!capability.is_empty());
        let replies = socket_replies(
            &runtime.join(VAULT_AGENT_SOCKET_FILE),
            &[
                envelope(
                    "minted",
                    "hello",
                    serde_json::json!({ "capability": capability }),
                ),
                envelope(
                    "forged",
                    "hello",
                    serde_json::json!({ "capability": "forged-capability" }),
                ),
            ],
        )
        .await;
        assert_eq!(
            result(&replies[0])["principal"],
            serde_json::json!(principal)
        );
        assert_eq!(
            result(&replies[1])["principal"],
            serde_json::json!("anonymous")
        );
        slot.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_exit_revokes_the_lease_of_the_minted_principal() {
        let (home, runtime) = isolated("session-exit-revoke");
        let identity = memory_identity();
        let host = start_with_identity(&home, &runtime, Arc::clone(&identity)).await;
        assert!(host.status().ready, "{:?}", host.status());
        let slot = VaultBrokerSlot::new();
        slot.publish(host).await;
        assert!(slot.is_ready());
        let principal = super::super::session_principal(Some("ws-exit"), "session-exit");
        let capability = slot.mint_session_capability(&principal).await.unwrap();
        let lease_id = issue_principal_lease(&principal, &home, identity.as_ref());
        // The same path the daemon's PTY exit callback takes, with no presence prompt.
        slot.revoke_session_capability(&principal, &capability)
            .await;
        let after_lease = socket_replies(
            &runtime.join(VAULT_AGENT_SOCKET_FILE),
            &[
                envelope(
                    "hello",
                    "hello",
                    serde_json::json!({ "capability": "forged-capability" }),
                ),
                envelope(
                    "status",
                    "lease_status",
                    serde_json::json!({ "lease_id": lease_id.to_string() }),
                ),
            ],
        )
        .await;
        assert_eq!(
            result(&after_lease[0])["principal"],
            serde_json::json!("anonymous")
        );
        assert_eq!(
            after_lease[1]
                .error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("DENIED")
        );
        slot.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_exit_revoke_by_principal_needs_no_capability_token() {
        let (home, runtime) = isolated("session-exit-revoke-no-token");
        let identity = memory_identity();
        let host = start_with_identity(&home, &runtime, Arc::clone(&identity)).await;
        assert!(host.status().ready, "{:?}", host.status());
        let slot = VaultBrokerSlot::new();
        slot.publish(host).await;
        let principal = super::super::session_principal(Some("ws-exit"), "session-no-token");
        let capability = slot.mint_session_capability(&principal).await.unwrap();
        let lease_id = issue_principal_lease(&principal, &home, identity.as_ref());

        // A post-handover successor has the principal but never the token: revocation is keyed
        // by principal, so the empty capability must still retire the lease and capability.
        slot.revoke_session_capability(&principal, "").await;
        let socket = runtime.join(VAULT_AGENT_SOCKET_FILE);
        let after_principal_revoke = socket_replies(
            &socket,
            &[
                envelope(
                    "hello",
                    "hello",
                    serde_json::json!({ "capability": capability }),
                ),
                envelope(
                    "status",
                    "lease_status",
                    serde_json::json!({ "lease_id": lease_id.to_string() }),
                ),
            ],
        )
        .await;
        assert_eq!(
            result(&after_principal_revoke[0])["principal"],
            serde_json::json!("anonymous")
        );
        assert_eq!(
            after_principal_revoke[1]
                .error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("DENIED")
        );
        slot.stop().await;
    }

    #[tokio::test]
    async fn close_time_revocations_flush_before_the_broker_stops() {
        let slot = VaultBrokerSlot::new();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        slot.spawn_revocation_task_for_test(async move {
            let _ = gate.await;
            flag.store(true, std::sync::atomic::Ordering::Release);
        });
        let trigger = async { release.send(()).expect("release the tracked revoker") };
        let ((), ()) = tokio::join!(slot.drain_revocations(), trigger);
        assert!(
            done.load(std::sync::atomic::Ordering::Acquire),
            "drain must not return before the tracked close-time revocation finishes"
        );
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_revocation_that_misses_the_drain_window_is_recorded_for_the_successor() {
        allow_file_identity();
        let (home, runtime) = isolated("pending-revocations");
        let slot = VaultBrokerSlot::new();
        slot.publish(start(&home, &runtime).await).await;
        assert!(slot.is_ready(), "{:?}", slot.status());

        // A task that never completes stands in for a revocation the broker cannot flush before
        // the writer lock has to be released. The pending list, not a log line, is what stops the
        // capability from being silently orphaned.
        slot.spawn_revocation_task_for_test(std::future::pending::<()>());
        let principal = super::super::session_principal(Some("ws-pending"), "session-pending");
        slot.unflushed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(principal.clone());
        slot.drain_revocations().await;

        let recorded: Vec<String> = serde_json::from_slice(
            &std::fs::read(home.join(PENDING_REVOCATIONS_FILE))
                .expect("an unflushed revocation must be recorded, not dropped"),
        )
        .expect("the record is a JSON list of principals");
        assert_eq!(recorded, vec![principal.clone()]);

        // `start` owns the replay, so the successor takes the writer lock and retries the recorded
        // work without the test calling the replay directly.
        slot.stop().await;
        let successor = VaultBrokerSlot::new();
        // Start on this test's own runtime: `VaultBrokerSlot::start` resolves the default daemon
        // runtime (`/tmp/ferryx-<uid>`), which a live daemon on the build host may already serve.
        successor.publish(start(&home, &runtime).await).await;
        assert!(successor.is_ready(), "{:?}", successor.status());
        assert!(
            !home.join(PENDING_REVOCATIONS_FILE).exists(),
            "a completed replay at start must clear the record"
        );
        successor.stop().await;
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_revocation_this_generation_could_not_complete_is_retried_when_the_broker_returns() {
        // The pane dies while this generation does not hold the writer lock, which is exactly the
        // window a handover drain opens. The revocation is recorded but cannot reach the broker.
        allow_file_identity();
        let (home, runtime) = isolated("retry-on-return");
        let slot = Arc::new(VaultBrokerSlot::new());
        slot.publish(start(&home, &runtime).await).await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        slot.drain_for_handover().await;
        assert!(
            !slot.is_ready(),
            "the drain must leave this generation unlocked"
        );

        let principal = super::super::session_principal(Some("ws-retry"), "session-retry");
        assert!(
            slot.spawn_revocation(principal.clone(), String::new(), String::new()),
            "the revocation must still be recorded while the broker is unavailable"
        );
        slot.drain_revocations().await;
        let recorded: Vec<String> = serde_json::from_slice(
            &std::fs::read(home.join(PENDING_REVOCATIONS_FILE))
                .expect("an unrevoked capability must stay named while the broker is gone"),
        )
        .expect("the record is a JSON list of principals");
        assert_eq!(recorded, vec![principal]);

        // Readiness returning is the retry trigger, and the retry finishes before the call that
        // restores readiness returns -- so there is no window in which a client sees a ready broker
        // whose predecessor's revocations are still pending.
        slot.restart_after_abort().await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        assert!(
            !home.join(PENDING_REVOCATIONS_FILE).exists(),
            "regaining the writer lock must retry the recorded revocation, not defer it to a restart"
        );
        slot.stop().await;
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_degraded_publish_leaves_the_record_for_the_generation_that_owns_the_broker() {
        // The ack boundary: a generation that never got the writer lock cannot revoke anything, so
        // it must not consume the record or adopt the work. The next owner retries exactly it.
        allow_file_identity();
        let (home, runtime) = isolated("retry-without-lock");
        let holder = VaultBrokerSlot::new();
        holder.publish(start(&home, &runtime).await).await;
        assert!(holder.is_ready(), "{:?}", holder.status());

        let principal = super::super::session_principal(Some("ws-locked"), "session-locked");
        write_pending_revocations(&home, std::slice::from_ref(&principal)).expect("record");

        // A second slot cannot take `broker.lock`, so it publishes a degraded status.
        let (_, other_runtime) = isolated("retry-without-lock-other");
        let contender = VaultBrokerSlot::new();
        contender.publish(start(&home, &other_runtime).await).await;
        assert!(
            !contender.is_ready(),
            "the contender must not have acquired the writer lock"
        );

        let recorded: Vec<String> = serde_json::from_slice(
            &std::fs::read(home.join(PENDING_REVOCATIONS_FILE))
                .expect("an unretried revocation must not be erased"),
        )
        .expect("the record is a JSON list of principals");
        assert_eq!(recorded, vec![principal]);
        assert!(
            contender
                .unflushed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "a generation without the writer lock must not adopt work it cannot complete"
        );
        holder.stop().await;
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_readiness_hook_runs_on_the_publish_transition_before_readiness_is_visible() {
        // The hook is the keeper queue's replay trigger. It must fire on the same readiness event
        // as the broker's own retry, and it must finish before any waiter can observe ready.
        allow_file_identity();
        let (home, runtime) = isolated("on-ready-hook");
        let slot = Arc::new(VaultBrokerSlot::new());
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_hook = Arc::clone(&observed);
        let status_hook = Arc::clone(&slot);
        slot.set_on_ready(Arc::new(move || {
            observed_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(status_hook.is_ready());
        }));

        slot.publish(start(&home, &runtime).await).await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        assert_eq!(
            *observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![false],
            "the hook must run before readiness is advertised"
        );

        slot.drain_for_handover().await;
        slot.restart_after_abort().await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        assert_eq!(
            *observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![false, false],
            "reattach/restart must replay on the same readiness transition"
        );
        slot.stop().await;
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_enqueue_records_the_principal_before_any_broker_request() {
        // `true` is the only answer a caller may treat as "recorded", because it drops its own
        // durable principal on it. A crash after this point must still leave the revocation named
        // on disk, so the write has to land before any broker request is made.
        allow_file_identity();
        let (home, runtime) = isolated("enqueue-records-first");
        let slot = Arc::new(VaultBrokerSlot::new());
        slot.publish(start(&home, &runtime).await).await;
        assert!(slot.is_ready(), "{:?}", slot.status());

        let principal = super::super::session_principal(Some("ws-record"), "session-record");
        assert!(
            slot.enqueue_pending_revocation(&principal),
            "a published broker must be able to record the revocation"
        );
        let recorded: Vec<String> = serde_json::from_slice(
            &std::fs::read(home.join(PENDING_REVOCATIONS_FILE))
                .expect("the principal must be recorded before the broker is asked"),
        )
        .expect("the record is a JSON list of principals");
        assert_eq!(recorded, vec![principal]);
        slot.stop().await;
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_tracked_revocation_leaves_nothing_for_the_successor_once_it_completes() {
        allow_file_identity();
        let (home, runtime) = isolated("tracked-revocation-completes");
        let slot = Arc::new(VaultBrokerSlot::new());
        slot.publish(start(&home, &runtime).await).await;
        assert!(slot.is_ready(), "{:?}", slot.status());

        let principal = super::super::session_principal(Some("ws-tracked"), "session-tracked");
        assert!(slot.spawn_revocation(principal, String::new(), String::new()));
        // `drain` joins the tracked task, so this waits for the confirmation instead of racing it.
        slot.drain_revocations().await;
        assert!(
            !home.join(PENDING_REVOCATIONS_FILE).exists(),
            "a confirmed revocation must not be left for the successor"
        );
        slot.stop().await;
    }

    #[tokio::test]
    async fn spawn_revocation_reports_false_when_nothing_can_record_it() {
        // No broker home means no durable record, so the caller must keep its own principal
        // instead of being told the revocation will be retried.
        let slot = Arc::new(VaultBrokerSlot::new());
        assert!(
            !slot.spawn_revocation("ferryx::nowhere".to_string(), String::new(), String::new()),
            "an unrecorded revocation must not report success"
        );
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn slot_publishes_readiness_and_clears_it_on_stop() {
        let slot = VaultBrokerSlot::new();
        assert!(!slot.is_ready());
        assert_eq!(
            slot.status().code,
            Some(VaultBrokerErrorCode::BrokerUnavailable)
        );
        allow_file_identity();
        let (home, runtime) = isolated("slot");
        slot.publish(VaultBrokerHost::start_in(home, runtime, scripted(), Duration::ZERO).await)
            .await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        slot.stop().await;
        assert!(!slot.is_ready());
        assert_eq!(slot.status(), VaultBrokerStatus::unavailable());
    }

    #[test]
    fn status_wire_shape_is_stable() {
        let status = VaultBrokerStatus {
            ready: false,
            code: Some(VaultBrokerErrorCode::BrokerBusy),
            writer_epoch: 3,
        };
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(
            json,
            r#"{"ready":false,"code":"BROKER_BUSY","writerEpoch":3}"#
        );
        assert_eq!(
            serde_json::from_str::<VaultBrokerStatus>(&json).unwrap(),
            status
        );
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn drain_for_handover_stops_accepting_agent_requests_flushes_and_releases_lock() {
        assert!(
            keyferryx_core::service::broker::DRAIN_TIMEOUT <= Duration::from_secs(5),
            "broker drain timeout must stay bounded at <= 5s"
        );
        let (home, runtime) = isolated("drain-handover");
        let mut host = start(&home, &runtime).await;
        assert!(host.status().ready, "{:?}", host.status());
        let epoch = host.status().writer_epoch;

        #[cfg(unix)]
        let agent_reader = {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let socket = runtime.join(VAULT_AGENT_SOCKET_FILE);
            let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            write_half
                .write_all(b"{\"id\":\"pre-drain\",\"method\":\"status\",\"params\":{}}\n")
                .await
                .unwrap();
            let mut reader = BufReader::new(read_half);
            let mut reply = String::new();
            tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply))
                .await
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(reply.trim()).unwrap();
            assert_eq!(parsed["id"], "pre-drain");
            assert!(
                parsed["error"].is_null(),
                "unexpected agent error: {parsed}"
            );
            (reader, write_half, socket)
        };

        tokio::time::timeout(Duration::from_secs(6), host.drain_for_handover())
            .await
            .expect("handover drain must complete within its bound")
            .expect("handover drain must flush cleanly");
        assert!(!host.status().ready);
        assert_eq!(
            host.status().code,
            Some(VaultBrokerErrorCode::BrokerUnavailable)
        );

        #[cfg(unix)]
        {
            use tokio::io::AsyncBufReadExt;
            let (mut reader, write_half, socket) = agent_reader;
            let mut eof_line = String::new();
            let bytes =
                tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut eof_line))
                    .await
                    .expect("idle agent connection must close after shutdown")
                    .unwrap();
            assert_eq!(bytes, 0, "drained broker must close idle agent connections");
            drop(reader);
            drop(write_half);
            assert!(
                tokio::net::UnixStream::connect(&socket).await.is_err(),
                "drained broker must refuse new agent connections"
            );
        }

        // WriterGuard must already be dropped: a successor with Duration::ZERO wait acquires.
        let successor = start(&home, &runtime).await;
        assert!(successor.status().ready, "{:?}", successor.status());
        assert_eq!(successor.status().writer_epoch, epoch + 1);

        let slot = VaultBrokerSlot::new();
        slot.publish(successor).await;
        let audit = slot
            .owner(
                "drain-audit-verify".to_owned(),
                serde_json::json!({ "method": "audit.verify", "params": {} }),
            )
            .await
            .unwrap();
        assert!(
            audit["entries"].as_u64().unwrap_or(0) >= 2,
            "drained broker must flush BrokerStopped into the shared audit chain: {audit}"
        );
        slot.stop().await;
    }

    // Needs the Linux file identity the broker opts into for tests (other OSes require the real keystore).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn abort_rollback_restarts_broker_clears_degraded_status_and_restores_owner_ops() {
        let (home, runtime) = isolated("abort-rollback");
        let slot = VaultBrokerSlot::new();
        slot.publish(start(&home, &runtime).await).await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        let epoch = slot.status().writer_epoch;

        // Simulate a handover drain followed by rollback/abort.
        slot.drain_for_handover().await;
        assert!(!slot.is_ready());
        assert_eq!(
            slot.status().code,
            Some(VaultBrokerErrorCode::BrokerUnavailable)
        );
        assert_eq!(
            slot.owner(
                "while-stopped".to_owned(),
                serde_json::json!({ "method": "audit.verify", "params": {} }),
            )
            .await,
            Err(crate::owner_ipc::OwnerError::Broker(
                VaultBrokerError::Unavailable
            ))
        );

        slot.restart_after_abort().await;
        assert!(slot.is_ready(), "{:?}", slot.status());
        assert_eq!(slot.status().code, None);
        assert_eq!(slot.status().writer_epoch, epoch + 1);

        let audit = slot
            .owner(
                "after-abort-verify".to_owned(),
                serde_json::json!({ "method": "audit.verify", "params": {} }),
            )
            .await
            .unwrap();
        assert!(
            audit["entries"].as_u64().unwrap_or(0) >= 2,
            "restarted broker must continue the audit chain: {audit}"
        );

        // Idempotent when already ready.
        slot.restart_after_abort().await;
        assert_eq!(slot.status().writer_epoch, epoch + 1);

        // Also recovers a slot stuck in degraded BROKER_BUSY status once the lock is released.
        let (_, other_runtime) = isolated("abort-degraded-other");
        let degraded = VaultBrokerSlot::new();
        degraded.publish(start(&home, &other_runtime).await).await;
        assert!(!degraded.is_ready());
        assert_eq!(
            degraded.status().code,
            Some(VaultBrokerErrorCode::BrokerBusy)
        );

        slot.stop().await;
        degraded.restart_after_abort().await;
        assert!(degraded.is_ready(), "{:?}", degraded.status());
        assert_eq!(degraded.status().code, None);
        assert_eq!(degraded.status().writer_epoch, epoch + 2);
        degraded.stop().await;
    }

    #[tokio::test]
    async fn loopback_serve_accepts_subsequent_requests_after_hello_token() {
        let (home, runtime) = isolated("loopback-auth");
        let mut host = start_with_identity(&home, &runtime, memory_identity()).await;
        assert!(host.status().ready, "{:?}", host.status());
        let broker = host.broker.clone().expect("broker running");
        let agent = loopback::LoopbackAgent::bind(&runtime).expect("bind loopback");
        let addr = agent.listener().local_addr().expect("local addr");
        let token = agent.token().clone();

        let server = tokio::spawn(async move {
            let (stream, _) = agent.listener().accept().await.expect("accept");
            loopback::serve(broker, stream, token, None).await;
        });

        let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);

        // 1. Before `hello`, any request must fail with UNAUTHORIZED.
        let unauth = envelope("1", "list", serde_json::json!({}));
        write_half
            .write_all(format!("{unauth}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let r1: Reply = serde_json::from_str(&line).unwrap();
        assert_eq!(
            r1.error.as_ref().map(|e| e.code.as_str()),
            Some("UNAUTHORIZED")
        );

        // 2. Rejected `hello` (valid token, invalid capability) must NOT authenticate the stream.
        let bad_hello = envelope(
            "2a",
            "hello",
            serde_json::json!({
                "capability": "not-a-valid-capability",
                "transport_token": agent_token_from(&runtime),
            }),
        );
        write_half
            .write_all(format!("{bad_hello}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let r2a: Reply = serde_json::from_str(&line).unwrap();
        assert!(
            r2a.error.is_some(),
            "invalid capability hello must fail: {r2a:?}"
        );

        let still_unauth = envelope("2b", "status", serde_json::json!({}));
        write_half
            .write_all(format!("{still_unauth}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let r2b: Reply = serde_json::from_str(&line).unwrap();
        assert_eq!(
            r2b.error.as_ref().map(|e| e.code.as_str()),
            Some("UNAUTHORIZED"),
            "failed hello must not authenticate loopback stream: {r2b:?}"
        );

        // 3. Valid `hello` with transport_token authenticates the TCP stream.
        let hello = envelope(
            "2",
            "hello",
            serde_json::json!({
                "transport_token": agent_token_from(&runtime),
            }),
        );
        write_half
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let r2: Reply = serde_json::from_str(&line).unwrap();
        assert!(r2.error.is_none(), "hello should succeed: {r2:?}");

        // 4. Subsequent non-`hello` calls on the same stream succeed without re-sending token.
        let status_req = envelope("3", "status", serde_json::json!({}));
        write_half
            .write_all(format!("{status_req}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let r3: Reply = serde_json::from_str(&line).unwrap();
        assert!(
            r3.error.is_none(),
            "authenticated loopback connection must succeed on follow-up requests: {r3:?}"
        );

        drop(write_half);
        drop(reader);
        let _ = server.await;
        host.stop().await;
    }

    fn agent_token_from(runtime: &Path) -> String {
        std::fs::read_to_string(runtime.join(VAULT_AGENT_TOKEN_FILE)).expect("read loopback token")
    }
}
