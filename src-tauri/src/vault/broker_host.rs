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

use keyferryx_core::presence::{OsPresence, Presence};
use keyferryx_core::service::protocol::{Envelope, Principal};
use keyferryx_core::service::{device_id, identity_store, Broker, BrokerConfig};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

/// Capability advertised only while this daemon holds the broker writer lock.
pub const VAULT_BROKER_CAPABILITY: &str = "vaultBrokerV1";
/// Unix rendezvous of the broker's agent surface, beside `daemon.sock`.
pub const VAULT_AGENT_SOCKET_FILE: &str = "vault-agent.sock";
/// Windows rendezvous of the broker's loopback agent surface.
pub const VAULT_AGENT_PORT_FILE: &str = "vault-agent.port";
/// Per-boot credential for the Windows loopback surface; presented in the broker's `hello`.
pub const VAULT_AGENT_TOKEN_FILE: &str = "vault-agent.token";
/// Runtime rendezvous exported to a pane when the broker is active.
#[cfg(unix)]
pub fn session_socket() -> PathBuf {
    crate::daemon::server::get_runtime_dir().join(VAULT_AGENT_SOCKET_FILE)
}

/// Runtime rendezvous exported to a pane when the broker is active.
#[cfg(not(unix))]
pub fn session_socket() -> PathBuf {
    crate::daemon::server::get_runtime_dir().join(VAULT_AGENT_PORT_FILE)
}

/// How long a successor retries a writer lock its predecessor is still releasing.
pub const BROKER_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
const BROKER_ACQUIRE_RETRY: Duration = Duration::from_millis(100);

/// Degraded-start reasons. A broker failure never stops the Ferryx daemon.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VaultBrokerErrorCode {
    KeychainUnavailable,
    BrokerBusy,
    BrokerUnavailable,
}

/// Observable broker state, also carried by `VaultStatusV1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultBrokerStatus {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<VaultBrokerErrorCode>,
    pub writer_epoch: u64,
}

impl VaultBrokerStatus {
    /// The state of a daemon whose broker is not (or no longer) running.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self {
            ready: false,
            code: Some(VaultBrokerErrorCode::BrokerUnavailable),
            writer_epoch: 0,
        }
    }
}

/// Host errors are typed at the IPC boundary; their messages never carry secrets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaultBrokerError {
    Busy,
    KeychainUnavailable,
    Unavailable,
}

impl VaultBrokerError {
    /// Stable wire code for callers of `VaultOwnerV1`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Busy => "BROKER_BUSY",
            Self::KeychainUnavailable => "KEYCHAIN_UNAVAILABLE",
            Self::Unavailable => "BROKER_UNAVAILABLE",
        }
    }

    const fn status_code(self) -> VaultBrokerErrorCode {
        match self {
            Self::Busy => VaultBrokerErrorCode::BrokerBusy,
            Self::KeychainUnavailable => VaultBrokerErrorCode::KeychainUnavailable,
            Self::Unavailable => VaultBrokerErrorCode::BrokerUnavailable,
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

/// Runs blocking vault work on a worker thread, keeping its distinct error type.
async fn blocking<T, F>(operation: F) -> Result<T, VaultBrokerError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, VaultBrokerError> + Send + 'static,
{
    match tokio::task::spawn_blocking(operation).await {
        Ok(result) => result,
        Err(error) => {
            tracing::error!(%error, "Vault blocking worker failed");
            Err(VaultBrokerError::Unavailable)
        }
    }
}

/// Runs an async broker operation whose internals do synchronous presence, SQLite and audit
/// work on a worker thread. The nested `block_on` keeps those blocking steps off executor threads.
async fn blocking_async<T, F, Fut>(operation: F) -> Result<T, VaultBrokerError>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, VaultBrokerError>> + Send,
{
    let runtime = tokio::runtime::Handle::current();
    blocking(move || runtime.block_on(operation())).await
}

/// Broker home: `<app data>/vault`, or `FERRYX_VAULT_HOME` when a test isolates it.
pub fn vault_home() -> PathBuf {
    if let Some(home) = std::env::var_os("FERRYX_VAULT_HOME") {
        return PathBuf::from(home);
    }
    if let Some(data) = std::env::var_os("FERRYX_DATA_DIR") {
        return PathBuf::from(data).join("vault");
    }
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support/Ferryx"));
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("Ferryx"));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|dir| dir.join("Ferryx"));
    base.unwrap_or_else(|| PathBuf::from(".ferryx")).join("vault")
}

/// One daemon generation's ownership of the broker. Dropping it does not release the writer
/// lock: only [`VaultBrokerHost::stop`] drains in-flight requests, flushes leases and audit, and
/// drops the guard, which is what stops a handover from forking the audit chain.
pub struct VaultBrokerHost {
    broker: Option<Arc<Broker>>,
    tasks: Option<JoinSet<()>>,
    status: VaultBrokerStatus,
    home: PathBuf,
}

impl VaultBrokerHost {
    /// Starts the broker at the daemon's runtime rendezvous.
    ///
    /// A degraded start leaves the daemon running; the reason is visible through
    /// [`VaultBrokerHost::status`] and never touches another owner's vault.
    pub async fn start(home: PathBuf) -> Self {
        let runtime = crate::daemon::server::get_runtime_dir();
        Self::start_in(home, runtime, Arc::new(OsPresence), BROKER_ACQUIRE_TIMEOUT).await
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
        let deadline = Instant::now() + wait;
        loop {
            let attempt = {
                let home = home.clone();
                let presence = Arc::clone(&presence);
                blocking(move || {
                    let store = identity_store(&home)
                        .map_err(|_| VaultBrokerError::KeychainUnavailable)?;
                    let device =
                        device_id(&home).map_err(|_| VaultBrokerError::KeychainUnavailable)?;
                    Broker::start(BrokerConfig::new(home, device, store), presence)
                        .map_err(|error| map_start_error(&error))
                })
                .await
            };
            let error = match attempt {
                Ok(broker) => return Self::from_broker(broker, home, runtime).await,
                Err(error) => error,
            };
            // Only a lock its predecessor is still draining is worth waiting for.
            if error != VaultBrokerError::Busy || Instant::now() >= deadline {
                return Self::degraded(home, error);
            }
            tokio::time::sleep(BROKER_ACQUIRE_RETRY).await;
        }
    }

    async fn from_broker(broker: Arc<Broker>, home: PathBuf, runtime: PathBuf) -> Self {
        let status = VaultBrokerStatus {
            ready: true,
            code: None,
            writer_epoch: broker.writer_epoch(),
        };
        match serve_agent_surface(Arc::clone(&broker), runtime).await {
            Ok(tasks) => Self {
                broker: Some(broker),
                tasks: Some(tasks),
                status,
                home,
            },
            Err(error) => {
                let _ = blocking_async(move || async move {
                    broker.shutdown().await.map_err(|_| VaultBrokerError::Unavailable)
                })
                .await;
                Self::degraded(home, error)
            }
        }
    }

    fn degraded(home: PathBuf, error: VaultBrokerError) -> Self {
        Self {
            broker: None,
            tasks: None,
            status: VaultBrokerStatus {
                ready: false,
                code: Some(error.status_code()),
                writer_epoch: 0,
            },
            home,
        }
    }

    /// Current readiness. The capability is advertised only while this is true.
    #[must_use]
    pub const fn status(&self) -> VaultBrokerStatus {
        self.status
    }

    /// Live broker, for owner operations.
    #[must_use]
    pub fn broker(&self) -> Option<&Arc<Broker>> {
        self.broker.as_ref()
    }

    /// Broker home used by this generation.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Drain in-flight requests, flush leases and audit, release `broker.lock`. Idempotent.
    pub async fn stop(&mut self) -> Result<(), VaultBrokerError> {
        let broker = self.broker.take();
        let tasks = self.tasks.take();
        if let Some(broker) = broker {
            // The listener tasks only leave their accept loops after the shutdown watch flips,
            // so signal and drain the broker before joining them.
            blocking_async(move || async move {
                broker.shutdown().await.map_err(|_| VaultBrokerError::Unavailable)
            })
            .await?;
        }
        if let Some(tasks) = tasks {
            keyferryx_core::service::stop_all(tasks).await;
        }
        self.status.ready = false;
        self.status.code = Some(VaultBrokerErrorCode::BrokerUnavailable);
        Ok(())
    }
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
    let bridge = blocking(move || loopback::LoopbackAgent::bind(&runtime)).await?;
    let mut tasks = JoinSet::new();
    let mut shutdown = broker.shutdown_signal();
    let serving = Arc::clone(&broker);
    tasks.spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                accepted = bridge.listener().accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let serving = Arc::clone(&serving);
                    let token = Arc::clone(bridge.token());
                    tokio::spawn(async move {
                        loopback::serve(serving, stream, token).await;
                    });
                }
            }
        }
    });
    Ok(tasks)
}

/// Running daemon's broker slot. One slot per daemon generation; every consumer reads the same
/// status, so capability advertisement, `VaultStatusV1` and `VaultOwnerV1` never disagree.
pub struct VaultBrokerSlot {
    status: std::sync::Mutex<VaultBrokerStatus>,
    host: tokio::sync::Mutex<Option<VaultBrokerHost>>,
}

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
        }
    }

    /// Readiness without waiting on a running owner operation.
    #[must_use]
    pub fn status(&self) -> VaultBrokerStatus {
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the broker holds its writer lock right now.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.status().ready
    }

    /// Starts the broker in `home` and publishes its state. A failed start is recorded, not
    /// returned: the daemon keeps serving every other surface.
    pub async fn start(&self, home: PathBuf) {
        let host = VaultBrokerHost::start(home).await;
        self.publish(host).await;
    }

    async fn publish(&self, host: VaultBrokerHost) {
        let status = host.status();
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
        *self.host.lock().await = status.ready.then_some(host);
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }

    /// Stops the broker, releasing the writer lock for a successor. Idempotent.
    pub async fn stop(&self) {
        let host = self.host.lock().await.take();
        if let Some(mut host) = host {
            if let Err(error) = host.stop().await {
                tracing::warn!(?error, "Vault broker did not stop cleanly");
            }
        }
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = VaultBrokerStatus::unavailable();
    }

    /// Runs one presence-gated owner operation. Refuses with `BROKER_UNAVAILABLE` while no
    /// broker holds the writer lock, so a client retries rather than acting unowned.
    pub async fn owner(
        &self,
        id: String,
        op: serde_json::Value,
    ) -> Result<serde_json::Value, VaultBrokerError> {
        let guard = self.host.lock().await;
        let host = guard.as_ref().ok_or(VaultBrokerError::Unavailable)?;
        let broker = host.broker().ok_or(VaultBrokerError::Unavailable)?;
        super::owner_ipc::dispatch(broker, id, op).await
    }

    /// Mints a capability bound to one Ferryx session principal.
    ///
    /// The broker persists it in its store metadata, so it survives a daemon handover. Returns
    /// `None` when no broker owns this generation or when the mint failed; a pane then starts
    /// without vault credentials rather than with an unbound token.
    pub async fn mint_session_capability(&self, principal: &str) -> Option<String> {
        let result = self
            .owner(
                "session-mint".to_owned(),
                serde_json::json!({
                    "method": "session.mint",
                    "params": { "principal": principal },
                }),
            )
            .await
            .ok()?;
        result.get("capability")?.as_str().map(str::to_owned)
    }

    /// Revokes one session capability and every lease issued to its principal.
    ///
    /// `owner_revoke` would prompt for presence on a normal pane exit, so lease revocation goes
    /// through the agent surface's `revoke_own`: the capability itself authorizes revoking what it
    /// granted. Capability removal is the broker's non-presence `session.revoke` owner method.
    pub async fn revoke_session_capability(&self, principal: &str, capability: &str) {
        let broker = {
            let guard = self.host.lock().await;
            let Some(host) = guard.as_ref() else { return };
            let Some(broker) = host.broker() else { return };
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
        if let Err(error) = leases {
            tracing::warn!(?error, "Session lease revocation failed");
        }
        if let Err(error) = self
            .owner(
                "session-revoke".to_owned(),
                serde_json::json!({
                    "method": "session.revoke",
                    "params": { "principal": principal },
                }),
            )
            .await
        {
            tracing::warn!(?error, "Session capability revocation failed");
        }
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
        let mut file = std::fs::File::create(path)?;
        file.write_all(contents)?;
        file.flush()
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

    fn issue_principal_lease(principal: &str, home: &Path) -> uuid::Uuid {
        let store = identity_store(home).unwrap();
        let device = device_id(home).unwrap();
        let identity = keyferryx_core::identity::load_for_broker(store.as_ref(), device).unwrap();
        let vault = keyferryx_core::store::Store::open(home, &identity, &[identity.recipient()])
            .unwrap();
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
        lease.lease_id
    }

    /// Each test gets its own home and runtime directory: the writer lock is per home and the
    /// agent socket is per runtime directory, so no test can disturb a live daemon or another
    /// test.
    fn isolated(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "ferryx-vault-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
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

    #[tokio::test]
    async fn session_capability_from_real_socket_mints_principal_and_rejects_forgery() {
        let (home, runtime) = isolated("session-capability");
        allow_file_identity();
        let host = start(&home, &runtime).await;
        assert!(host.status().ready);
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
                envelope("minted", "hello", serde_json::json!({ "capability": capability })),
                envelope("forged", "hello", serde_json::json!({ "capability": "forged-capability" })),
            ],
        )
        .await;
        assert_eq!(result(&replies[0])["principal"], serde_json::json!(principal));
        assert_eq!(result(&replies[1])["principal"], serde_json::json!("anonymous"));
        slot.stop().await;
    }

    #[tokio::test]
    async fn session_exit_revokes_the_lease_of_the_minted_principal() {
        allow_file_identity();
        let (home, runtime) = isolated("session-exit-revoke");
        let host = start(&home, &runtime).await;
        assert!(host.status().ready);
        let slot = VaultBrokerSlot::new();
        slot.publish(host).await;
        assert!(slot.is_ready());
        let principal = super::super::session_principal(Some("ws-exit"), "session-exit");
        let capability = slot.mint_session_capability(&principal).await.unwrap();
        let lease_id = issue_principal_lease(&principal, &home);
        let socket = runtime.join(VAULT_AGENT_SOCKET_FILE);
        let before = socket_replies(
            &socket,
            &[
                envelope("hello", "hello", serde_json::json!({ "capability": capability.clone() })),
                envelope(
                    "status",
                    "lease_status",
                    serde_json::json!({ "lease_id": lease_id.to_string() }),
                ),
            ],
        )
        .await;
        assert_eq!(result(&before[0])["principal"], serde_json::json!(principal));
        assert_eq!(result(&before[1])["revoked"], serde_json::json!(false));

        // The same path the daemon's PTY exit callback takes, with no presence prompt.
        slot.revoke_session_capability(&principal, &capability).await;

        let after_hello = socket_replies(
            &socket,
            &[envelope(
                "after-exit",
                "hello",
                serde_json::json!({ "capability": capability }),
            )],
        )
        .await;
        assert_eq!(
            result(&after_hello[0])["principal"],
            serde_json::json!("anonymous")
        );
        let after_lease = socket_replies(
            &socket,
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
        assert_eq!(result(&after_lease[1])["revoked"], serde_json::json!(true));
        slot.stop().await;
    }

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
        slot.publish(
            VaultBrokerHost::start_in(home, runtime, scripted(), Duration::ZERO).await,
        )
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
        assert_eq!(json, r#"{"ready":false,"code":"BROKER_BUSY","writerEpoch":3}"#);
        assert_eq!(
            serde_json::from_str::<VaultBrokerStatus>(&json).unwrap(),
            status
        );
    }
}
