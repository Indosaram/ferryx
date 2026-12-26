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
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use ferryx_daemon_client::vault::broker_host::{
    VaultBrokerErrorCode, VaultBrokerStatus, VAULT_BROKER_CAPABILITY,
};
use keyferryx_core::presence::Presence;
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
    crate::daemon::server::get_runtime_dir().join(VAULT_AGENT_SOCKET_FILE)
}

/// Runtime rendezvous exported to a pane when the broker is active.
#[cfg(not(unix))]
#[must_use]
pub fn session_socket() -> PathBuf {
    crate::daemon::server::get_runtime_dir().join(VAULT_AGENT_PORT_FILE)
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

pub use ferryx_vault::vault_home;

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
    /// Identity store a test injected in place of keyferryx's platform selection. Test builds
    /// only: production always opens the store keyferryx picks for `home`.
    #[cfg(test)]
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
        #[cfg(test)]
        if let Some(identity) = &self.identity {
            return Ok(Arc::clone(identity));
        }
        identity_store(&self.home)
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
        let runtime = crate::daemon::server::get_runtime_dir();
        Self::start_in_with_browser_fill(
            home,
            runtime,
            super::broker_presence(),
            BROKER_ACQUIRE_TIMEOUT,
            browser_fill_handler,
        )
        .await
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
            #[cfg(test)]
            identity: None,
        };
        Self::start_target(target, wait).await
    }

    /// Like [`Self::start_in`], but the broker keeps its identity in `identity` instead of the
    /// store keyferryx selects for the platform (on macOS the login keychain, which is locked in
    /// an SSH or launchd background session). Test builds only.
    #[cfg(test)]
    pub(crate) async fn start_in_with_identity(
        home: PathBuf,
        runtime: PathBuf,
        presence: Arc<dyn Presence>,
        wait: Duration,
        identity: Arc<dyn keyferryx_core::identity::IdentityStore + Send + Sync>,
    ) -> Self {
        let target = RestartTarget {
            home,
            runtime,
            presence,
            browser_fill_handler: None,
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
            remote_stop_reason: None,
        };
        match serve_agent_surface(Arc::clone(&broker), target.runtime.clone()).await {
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
                remote_stop_reason: None,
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

/// Publishes the pending list the way the broker publishes its own state: staged, fsynced and
/// renamed, so a successor never reads a half-written document and never sees a shrunken one.
fn write_pending_revocations(home: &Path, principals: &[String]) -> std::io::Result<()> {
    use std::io::Write as _;

    std::fs::create_dir_all(home)?;
    let path = home.join(PENDING_REVOCATIONS_FILE);
    let json = serde_json::to_vec_pretty(principals).map_err(std::io::Error::other)?;
    let staged = path.with_extension(format!("tmp-{}", std::process::id()));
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
) -> Result<JoinSet<()>, VaultBrokerError> {
    use keyferryx_core::service::transport::UnixEndpoint;

    let path = runtime.join(VAULT_AGENT_SOCKET_FILE);
    // `UnixEndpoint::bind` removes a stale socket and sets 0600 on the new one.
    blocking_async(move || async move {
        let endpoint = UnixEndpoint::bind(path, true).map_err(|error| {
            tracing::warn!(%error, "Vault agent socket could not be prepared");
            VaultBrokerError::Unavailable
        })?;
        keyferryx_core::service::start_all(broker, vec![Box::new(endpoint)])
            .await
            .map_err(|_| VaultBrokerError::Unavailable)
    })
    .await
}

/// Hosts without unix sockets: a loopback listener that verifies the per-boot token before it
/// dispatches anything, because the filesystem gives no ownership boundary there.
#[cfg(not(unix))]
async fn serve_agent_surface(
    broker: Arc<Broker>,
    runtime: PathBuf,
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
                    let Ok((stream, _)) = accepted else { break };
                    let serving = Arc::clone(&serving);
                    let token = Arc::clone(bridge.token());
                    ferryx_foundation::task::spawn(async move {
                        loopback::serve(serving, stream, token).await;
                    });
                }
            }
        }
    }));
    Ok(tasks)
}

/// Running daemon's broker slot. One slot per daemon generation; every consumer reads the same
/// status, so capability advertisement, `VaultStatusV1` and `VaultOwnerV1` never disagree.
pub struct VaultBrokerSlot {
    status: std::sync::Mutex<VaultBrokerStatus>,
    host: tokio::sync::Mutex<Option<VaultBrokerHost>>,
    target: std::sync::Mutex<Option<RestartTarget>>,
    revocations: std::sync::Mutex<JoinSet<()>>,
    /// Broadcast hub for remote sealed-lease revocations. Separate from `revocations`, which
    /// tracks close-time session-capability revocation tasks.
    remote_revocations: super::remote_lease::RemoteLeaseRevocationHub,
    /// Principals whose close-time revocation has not completed yet. A task removes its own entry
    /// on success, so whatever is still listed when the drain gives up is exactly what must be
    /// retried by the next generation.
    unflushed: std::sync::Mutex<Vec<String>>,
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
    /// Remote-mode service serving `vault-agent.sock` from grants a paired master sealed to this
    /// machine. Present only when remote mode was asked for by name; it never holds the writer
    /// lock, so readiness stays false while it serves.
    remote: tokio::sync::Mutex<Option<super::remote_service::RemoteVaultService>>,
    /// Where pending-approval changes go (the daemon's desktop event channel). Set once per
    /// daemon generation; without it the approval card only sees what it read at mount.
    approvals_sink: std::sync::OnceLock<ApprovalsSink>,
    /// Remote-attested approval coordinator (plan todo 13), wired once by the daemon.
    remote_approvals: std::sync::OnceLock<Arc<super::remote_approval::RemoteApprovalService>>,
}

/// Receives `(event name, payload)` for every change to the broker's pending approvals.
pub type ApprovalsSink = Arc<dyn Fn(&'static str, serde_json::Value) + Send + Sync>;

/// Event the desktop approval card listens for (`ui/src/lib/vault.ts` `VAULT_APPROVALS_EVENT`).
/// The payload is the same list `approvals.list` returns.
pub const VAULT_APPROVALS_EVENT: &str = "vault-approvals-changed";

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
            remote_revocations: super::remote_lease::RemoteLeaseRevocationHub::new(),
            unflushed: std::sync::Mutex::new(Vec::new()),
            on_ready: std::sync::OnceLock::new(),
            browser_fill_handler: std::sync::Mutex::new(None),
            remote: tokio::sync::Mutex::new(None),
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

    /// Whether `vault-agent.sock` is served right now, by the local broker or by remote mode.
    ///
    /// A degraded local start (`BROKER_BUSY`, keystore unavailable) serves nothing, so it answers
    /// `false` here; that is not evidence of being a remote and never starts remote mode.
    pub async fn serves_agent_socket(&self) -> bool {
        if self.host.lock().await.is_some() {
            return true;
        }
        self.is_remote().await
    }

    /// Whether a remote-mode service is published and still serving.
    pub async fn is_remote(&self) -> bool {
        self.remote
            .lock()
            .await
            .as_ref()
            .is_some_and(super::remote_service::RemoteVaultService::is_serving)
    }

    /// Publishes a remote-mode service as this slot's agent surface.
    ///
    /// Readiness stays false: the writer lock belongs to the master, and advertising
    /// `vaultBrokerV1` here would claim ownership of a vault this machine does not hold. A
    /// previously published remote service is stopped first so only one surface owns the socket.
    pub async fn publish_remote(&self, service: super::remote_service::RemoteVaultService) {
        let previous = self.remote.lock().await.replace(service);
        if let Some(previous) = previous {
            previous.stop();
        }
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.ready = false;
        status.remote_stop_reason = None;
    }

    /// Records a broker that is not serving, with the reason it is not.
    ///
    /// Any live local host is drained first so its writer lock is released rather than dropped,
    /// and any remote surface is stopped: after this call nothing serves the agent socket. The
    /// recorded status is never ready.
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

    async fn stop_remote(&self) {
        if let Some(service) = self.remote.lock().await.take() {
            service.stop();
        }
    }

    /// Broadcast hub notified whenever a master owner revoke succeeds.
    #[must_use]
    pub fn remote_revocations(&self) -> &super::remote_lease::RemoteLeaseRevocationHub {
        &self.remote_revocations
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
    pub fn set_remote_approvals(
        &self,
        service: Arc<super::remote_approval::RemoteApprovalService>,
    ) {
        let _ = self.remote_approvals.set(service);
    }

    /// Remote-attested approval service installed on this slot, if any.
    #[must_use]
    pub fn remote_approvals(&self) -> Option<Arc<super::remote_approval::RemoteApprovalService>> {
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
            let device = device_id(&target.home)
                .map_err(|_| VaultBrokerError::KeychainUnavailable)?;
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

    /// Records why a remote lease surface stopped itself, so daemon status can surface it.
    pub fn set_remote_stop_reason(&self, reason: Option<String>) {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remote_stop_reason = reason;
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
        let handler = self
            .browser_fill_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.start_with_browser_fill(home, handler).await;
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
            VaultBrokerHost::start_with_browser_fill_handler(home.clone(), browser_fill_handler)
                .await;
        self.publish(host).await;
    }

    pub(crate) async fn publish(&self, host: VaultBrokerHost) {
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
        if status.ready {
            // The local broker owns the vault and has just bound the agent socket itself; a remote
            // surface left running would answer for a master this machine no longer defers to.
            self.stop_remote().await;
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
        // A remote surface must not outlive its generation: left running it would keep serving
        // `exec` after handover with its revocation reader gone.
        self.stop_remote().await;
    }

    /// Records `principal` in the pending list *before* any broker request is made, and publishes
    /// that list to disk.
    ///
    /// The write is what makes an enqueued revocation survive this process: an in-memory list is
    /// lost on a crash, and the caller that trusted it would have dropped its own durable record of
    /// a still-live capability. Returns whether the list reached disk, which is the only answer a
    /// caller may treat as "this revocation will not be forgotten".
    pub(crate) fn enqueue_pending_revocation(&self, principal: &str) -> bool {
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
    pub(crate) fn spawn_tracked_revocation(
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

    #[cfg(test)]
    pub(crate) fn spawn_revocation_task_for_test(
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
    ) -> Result<Option<super::account_mailbox::SealedVaultPolicyRecord>, super::policy_sync::PolicySyncError>
    {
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
        sealed: super::account_mailbox::SealedVaultPolicyRecord,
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
        paired_hosts: Option<crate::paired_host::service::PairedHostService>,
    ) -> super::owner_ipc::OwnerResult {
        if let Some(result) = super::owner_ipc::try_dispatch_mcp(&op).await {
            return result;
        }
        if let Some(result) =
            super::remote_approval::try_dispatch_owner_op(self, &op, paired_hosts.as_ref()).await
        {
            return result;
        }
        let broadcast_revoke = super::remote_lease::revoke_from_owner_op(&op);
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
        if let (Ok(_), Some(revoke)) = (&result, broadcast_revoke) {
            self.remote_revocations.broadcast(revoke);
        }
        result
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
                VaultBrokerHost::start_with_browser_fill_handler(vault_home(), slot_handler).await
            }
        };
        // `publish` retries what was recorded while this generation did not own the broker, so an
        // abort recovers the work here instead of waiting for a `start` that may never run again.
        self.publish(host).await;
    }
}

#[cfg(not(unix))]
mod loopback {
    //! Authenticated loopback agent surface for hosts without unix sockets.
    //!
    //! The pinned broker accepts a transport token in `hello` but its own TCP endpoint does not
    //! pass one, so this bridge verifies the token before dispatching a frame: possessing
    //! `vault-agent.port` is not enough to reach the vault.

    use std::io;
    use std::sync::Arc;

    use keyferryx_core::service::protocol::{Envelope, ErrorBody, Principal, Reply};
    use keyferryx_core::service::{agent, Broker};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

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
        crate::ssh::helper_runtime::private_file(path).map_err(io::Error::other)?;
        Ok(())
    }

    /// Serves one connection until the peer leaves.
    pub async fn serve(broker: Arc<Broker>, stream: tokio::net::TcpStream, token: Arc<str>) {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut principal = Principal::Anonymous;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let reply = if presents_token(&line, &token) {
                agent::handle_line(&broker, &mut principal, line.trim_end(), Some(&token)).await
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
                == Some(token)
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
                remote_stop_reason: None,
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
            remote_stop_reason: None,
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
            Err(crate::vault::owner_ipc::OwnerError::Broker(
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

    #[cfg(unix)]
    // Owner control is admitted only for a connection whose peer the kernel names, which this
    // test proves through a unix socket pair.
    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_handover_commit_and_abort_paths_manage_vault_broker_and_capability() {
        use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
        use crate::daemon::server::DaemonServer;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        async fn exchange(server: &Arc<DaemonServer>, request: DaemonRequest) -> DaemonResponse {
            // A real socket pair, so the kernel names this test process as the peer. `VaultOwnerV1`
            // is owner control and is refused to a connection whose process cannot be identified,
            // which is what an in-process duplex is.
            let (client, server_side) = tokio::net::UnixStream::pair().unwrap();
            let handler = Arc::clone(server);
            let serving =
                tokio::spawn(async move { handler.handle_unix_client(server_side).await });
            let (read_half, mut write_half) = client.into_split();
            let mut frame = serde_json::to_value(&request).unwrap();
            if let (Some(token), serde_json::Value::Object(map)) =
                (server.transport_token(), &mut frame)
            {
                map.insert("token".into(), token.into());
            }
            let mut line = frame.to_string();
            line.push('\n');
            write_half.write_all(line.as_bytes()).await.unwrap();
            let mut reply = String::new();
            tokio::time::timeout(
                Duration::from_secs(10),
                BufReader::new(read_half).read_line(&mut reply),
            )
            .await
            .expect("daemon handover request must answer promptly")
            .unwrap();
            drop(write_half);
            serving.abort();
            serde_json::from_str(reply.trim()).unwrap()
        }

        // Path 1: AbortHandover restarts a drained broker and restores vaultBrokerV1 + VaultOwnerV1.
        let abort_root = tempfile::tempdir().unwrap();
        let (abort_home, abort_runtime) = isolated("daemon-wire-abort");
        let abort_server = Arc::new(DaemonServer::new_with_paths(
            Some(abort_root.path().join("config")),
            Some(abort_root.path().join("auth")),
        ));
        let abort_host = start_with_identity(&abort_home, &abort_runtime, memory_identity()).await;
        abort_server.vault.publish(abort_host).await;
        let epoch = match exchange(&abort_server, DaemonRequest::VaultStatusV1).await {
            DaemonResponse::VaultStatusV1Ok { status } => {
                assert!(status.ready);
                status.writer_epoch
            }
            other => panic!("expected VaultStatusV1Ok, got {other:?}"),
        };
        match exchange(&abort_server, DaemonRequest::GetCapabilities).await {
            DaemonResponse::CapabilitiesOk { capabilities } => {
                assert!(
                    capabilities.iter().any(|c| c == VAULT_BROKER_CAPABILITY),
                    "ready broker must advertise {VAULT_BROKER_CAPABILITY}: {capabilities:?}"
                );
            }
            other => panic!("expected CapabilitiesOk, got {other:?}"),
        }

        abort_server
            .handover_manager
            .force_prepared_for_test(abort_root.path().join("legacy-abort.sock"));
        abort_server.handover_manager.set_retirement_action(|| {});
        abort_server.vault.drain_for_handover().await;

        match exchange(&abort_server, DaemonRequest::GetCapabilities).await {
            DaemonResponse::CapabilitiesOk { capabilities } => {
                assert!(
                    !capabilities.iter().any(|c| c == VAULT_BROKER_CAPABILITY),
                    "drained broker must not advertise {VAULT_BROKER_CAPABILITY}: {capabilities:?}"
                );
            }
            other => panic!("expected CapabilitiesOk, got {other:?}"),
        }

        assert!(matches!(
            exchange(&abort_server, DaemonRequest::AbortHandover).await,
            DaemonResponse::AbortHandoverOk
        ));
        match exchange(&abort_server, DaemonRequest::VaultStatusV1).await {
            DaemonResponse::VaultStatusV1Ok { status } => {
                assert!(
                    status.ready,
                    "AbortHandover must restart the vault broker: {status:?}"
                );
                assert_eq!(status.code, None);
                assert_eq!(status.writer_epoch, epoch + 1);
            }
            other => panic!("expected VaultStatusV1Ok, got {other:?}"),
        }
        match exchange(&abort_server, DaemonRequest::GetCapabilities).await {
            DaemonResponse::CapabilitiesOk { capabilities } => {
                assert!(
                    capabilities.iter().any(|c| c == VAULT_BROKER_CAPABILITY),
                    "AbortHandover must restore {VAULT_BROKER_CAPABILITY}: {capabilities:?}"
                );
            }
            other => panic!("expected CapabilitiesOk, got {other:?}"),
        }
        match exchange(
            &abort_server,
            DaemonRequest::VaultOwnerV1 {
                op: serde_json::json!({ "method": "audit.verify", "params": {} }),
            },
        )
        .await
        {
            DaemonResponse::VaultOwnerV1Ok { result } => {
                assert!(
                    result["entries"].as_u64().unwrap_or(0) >= 2,
                    "VaultOwnerV1 must work after AbortHandover: {result}"
                );
            }
            other => panic!("expected VaultOwnerV1Ok, got {other:?}"),
        }
        abort_server.vault.stop().await;

        // Path 2: CommitHandover drains the broker and releases broker.lock for the successor.
        let commit_root = tempfile::tempdir().unwrap();
        let (commit_home, commit_runtime) = isolated("daemon-wire-commit");
        let commit_identity = memory_identity();
        let commit_server = Arc::new(DaemonServer::new_with_paths(
            Some(commit_root.path().join("config")),
            Some(commit_root.path().join("auth")),
        ));
        let commit_host =
            start_with_identity(&commit_home, &commit_runtime, Arc::clone(&commit_identity)).await;
        commit_server.vault.publish(commit_host).await;
        let commit_epoch = commit_server.vault.status().writer_epoch;
        commit_server
            .handover_manager
            .force_prepared_for_test(commit_root.path().join("legacy-commit.sock"));
        commit_server.handover_manager.set_retirement_action(|| {});

        assert!(matches!(
            exchange(
                &commit_server,
                DaemonRequest::CommitHandover {
                    legacy_socket_path: None,
                },
            )
            .await,
            DaemonResponse::CommitHandoverOk
        ));
        assert!(!commit_server.vault.is_ready());
        assert_eq!(
            commit_server.vault.status().code,
            Some(VaultBrokerErrorCode::BrokerUnavailable)
        );
        let mut successor =
            start_with_identity(&commit_home, &commit_runtime, commit_identity).await;
        assert!(successor.status().ready, "{:?}", successor.status());
        assert_eq!(successor.status().writer_epoch, commit_epoch + 1);
        successor.stop().await.unwrap();
    }
}
