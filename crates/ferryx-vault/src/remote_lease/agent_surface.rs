//! The remote machine's `vault-agent.sock` surface, backed by [`RemoteVaultBroker`].
//!
//! On a vault-owning master this rendezvous is served by the keyferryx broker. On a remote
//! machine there is no `vault.db` and no writer lock, so the same path is served here instead:
//! requests are fulfilled by asking the master for a sealed grant, and unsealed values live only
//! in the broker's `Zeroizing` memory.

use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

use keyferryx_core::service::protocol::{Envelope, ErrorBody, Reply};
#[cfg(unix)]
use keyferryx_core::service::transport::verify_unix_peer;
use keyferryx_core::service::transport::{read_frame, MAX_FRAME_BYTES};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use uuid::Uuid;

use super::master_client::MasterLeaseClient;
use super::{
    PinnedExecInvocation, RemoteLeaseError, RemoteVaultBroker, VaultLeaseRequestV1, VaultRevokeV1,
};
use crate::broker_host::VAULT_AGENT_SOCKET_FILE;
#[cfg(not(unix))]
use crate::broker_host::{VAULT_AGENT_PORT_FILE, VAULT_AGENT_TOKEN_FILE};

const METHOD_HELLO: &str = "hello";
const METHOD_LEASE_REQUEST: &str = "lease.request";
const METHOD_EXEC: &str = "exec";
const METHOD_STATUS: &str = "status";
const MAX_EXEC_TIMEOUT_MS: u64 = 300_000;

/// A running remote-mode agent surface: one bound socket and its dispatch loop.
#[derive(Clone)]
pub struct RemoteVaultAgentSurface {
    broker: Arc<RemoteVaultBroker>,
    shutdown: Arc<tokio::sync::watch::Sender<bool>>,
    stop_reason: Arc<std::sync::Mutex<Option<&'static str>>>,
    /// The rendezvous this surface bound (`vault-agent.sock`, or the loopback port file).
    /// Removed synchronously on shutdown, so no new agent can find the surface while the accept
    /// task is still waking up to drop its listener.
    rendezvous: Arc<std::path::PathBuf>,
}

impl RemoteVaultAgentSurface {
    /// Binds the remote agent surface at `runtime/vault-agent.sock`.
    ///
    /// # Errors
    /// Returns [`RemoteLeaseError::BrokerUnavailable`] when the socket cannot be bound.
    #[cfg(unix)]
    pub async fn start_in(
        runtime: &Path,
        broker: Arc<RemoteVaultBroker>,
        master: Arc<dyn MasterLeaseClient>,
    ) -> Result<Self, RemoteLeaseError> {
        let path = runtime.join(VAULT_AGENT_SOCKET_FILE);
        remove_stale_socket(&path)?;
        let listener = bind_owner_only(&path)?;
        let shutdown = Arc::new(tokio::sync::watch::channel(false).0);
        let stop_reason = Arc::new(std::sync::Mutex::new(None));
        let rendezvous = Arc::new(path);
        let serving = Self {
            broker: Arc::clone(&broker),
            shutdown: Arc::clone(&shutdown),
            stop_reason: Arc::clone(&stop_reason),
            rendezvous: Arc::clone(&rendezvous),
        };
        ferryx_foundation::task::spawn(async move { accept_loop(listener, serving, master).await });
        Ok(Self {
            broker,
            shutdown,
            stop_reason,
            rendezvous,
        })
    }

    /// Binds the remote agent surface on hosts without unix sockets.
    ///
    /// There is no filesystem ownership boundary on Windows, so the rendezvous is a loopback
    /// listener published as `vault-agent.port` beside a per-boot `vault-agent.token`. Possessing
    /// the port is not enough: the first frame must be `hello` carrying that boot's token.
    ///
    /// # Errors
    /// Returns [`RemoteLeaseError::BrokerUnavailable`] when the listener or its files cannot be
    /// created, so the daemon keeps serving its other surfaces instead of half-starting.
    #[cfg(not(unix))]
    pub async fn start_in(
        runtime: &Path,
        broker: Arc<RemoteVaultBroker>,
        master: Arc<dyn MasterLeaseClient>,
    ) -> Result<Self, RemoteLeaseError> {
        let bridge = bind_loopback(runtime)?;
        let shutdown = Arc::new(tokio::sync::watch::channel(false).0);
        let stop_reason = Arc::new(std::sync::Mutex::new(None));
        let rendezvous = Arc::new(runtime.join(VAULT_AGENT_PORT_FILE));
        let serving = Self {
            broker: Arc::clone(&broker),
            shutdown: Arc::clone(&shutdown),
            stop_reason: Arc::clone(&stop_reason),
            rendezvous: Arc::clone(&rendezvous),
        };
        ferryx_foundation::task::spawn(async move {
            accept_loop_loopback(bridge, serving, master).await
        });
        Ok(Self {
            broker,
            shutdown,
            stop_reason,
            rendezvous,
        })
    }

    /// Number of unsealed grants currently held in memory.
    #[must_use]
    pub fn active_grant_count(&self) -> usize {
        self.broker.active_grant_count()
    }

    /// Stops accepting, ends every live connection and drops every unsealed grant, so no `exec`
    /// surface and no plaintext outlives the service.
    pub fn shutdown(&self) {
        // `send` is a no-op while nothing is subscribed, and this channel's own receiver was
        // dropped at construction, so a stop issued before any waiter subscribed was lost and the
        // surface kept serving. `send_replace` always stores the value every later reader sees.
        if !self.shutdown.send_replace(true) {
            // First stop only: a successor may already have bound a fresh socket at this path,
            // and a repeated stop must not unlink it.
            self.remove_rendezvous();
        }
        self.broker.apply_revoke(&VaultRevokeV1::all());
    }

    /// Unlinks the rendezvous so a new agent cannot reach this surface. The listener itself is
    /// dropped by the accept task when it observes the shutdown; until then the kernel would still
    /// queue connects addressed to the path, which is why the path goes first.
    fn remove_rendezvous(&self) {
        match std::fs::remove_file(self.rendezvous.as_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                %error,
                path = %self.rendezvous.display(),
                "Remote vault agent rendezvous could not be removed on stop"
            ),
        }
    }

    /// Stops serving because revocation coverage was lost, recording why.
    pub fn shutdown_unrecoverable(&self, reason: &'static str) {
        *self
            .stop_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason);
        self.shutdown();
    }

    /// Why the surface stopped on its own, when it did.
    #[must_use]
    pub fn stop_reason(&self) -> Option<&'static str> {
        *self
            .stop_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Resolves once [`Self::shutdown`] has been called, for a task that must stop with the surface.
    pub async fn stopping(&self) {
        let mut stopped = self.shutdown.subscribe();
        while !*stopped.borrow_and_update() {
            if stopped.changed().await.is_err() {
                return;
            }
        }
    }

    /// Whether the accept loop is still running.
    #[must_use]
    pub fn is_serving(&self) -> bool {
        !*self.shutdown.borrow()
    }
}

/// Binds the agent socket so that no other user can ever connect to it, without touching the
/// process umask.
///
/// The socket is bound inside a fresh private directory (created exclusively, mode 0700), made
/// 0600, and only then renamed onto `path`. Until the rename nothing outside this uid can traverse
/// to the socket, and after it the socket is already 0600, so there is no window under a wider
/// mode. A bound unix socket keeps working across a rename: connects resolve the path to the same
/// socket inode.
///
/// The umask is deliberately left alone. It is process-wide, so narrowing it around `bind` also
/// narrowed every directory and file another thread created in that window -- a 0700 directory
/// came out 0600, with no search bit, and the next access to it failed with EACCES.
#[cfg(unix)]
fn bind_owner_only(path: &Path) -> Result<tokio::net::UnixListener, RemoteLeaseError> {
    use std::os::unix::fs::DirBuilderExt as _;

    let parent = path.parent().ok_or(RemoteLeaseError::BrokerUnavailable)?;
    // Short names on purpose: a unix socket path is capped at 104-108 bytes, and the staged path
    // is the longer of the two. `.vb-<8 hex>/s` adds 14 bytes to the parent instead of the final
    // name's 17.
    let nonce = Uuid::new_v4().simple().to_string();
    let staging = parent.join(format!(".vb-{}", &nonce[..8]));
    // `create` (not `create_all`) refuses an existing path, so the directory is ours alone.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    let bound = (|| {
        // A umask can only clear bits, so state the mode rather than trust the requested one.
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700))?;
        let staged = staging.join("s");
        let listener = tokio::net::UnixListener::bind(&staged)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&staged, path)?;
        Ok::<_, std::io::Error>(listener)
    })();
    if let Err(error) = std::fs::remove_dir_all(&staging) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(%error, path = %staging.display(), "Vault agent bind staging directory was not removed");
        }
    }
    bound.map_err(|error| {
        tracing::warn!(%error, path = %path.display(), "Vault agent socket could not be bound");
        RemoteLeaseError::BrokerUnavailable
    })
}

#[cfg(unix)]
async fn accept_loop(
    listener: tokio::net::UnixListener,
    surface: RemoteVaultAgentSurface,
    master: Arc<dyn MasterLeaseClient>,
) {
    let mut stopped = surface.shutdown.subscribe();
    loop {
        if *stopped.borrow() {
            break;
        }
        let accepted = tokio::select! {
            _ = stopped.changed() => break,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else { break };
        let broker = Arc::clone(&surface.broker);
        let master = Arc::clone(&master);
        let shutdown = Arc::clone(&surface.shutdown);
        ferryx_foundation::task::spawn(async move {
            let _ = serve_connection(&broker, master, stream, shutdown).await;
        });
    }
}

/// A loopback listener plus the token this boot requires on the first frame.
#[cfg(not(unix))]
struct LoopbackBridge {
    listener: tokio::net::TcpListener,
    token: Arc<str>,
}

/// Binds loopback and publishes the port and this boot's token.
///
/// The token is written first, matching the master's bridge: a reader must never see a port whose
/// token still belongs to the previous boot.
#[cfg(not(unix))]
fn bind_loopback(runtime: &Path) -> Result<LoopbackBridge, RemoteLeaseError> {
    let token: Arc<str> = Arc::from(Uuid::new_v4().simple().to_string());
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    let port = listener
        .local_addr()
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    let listener = tokio::net::TcpListener::from_std(listener)
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    write_private(&runtime.join(VAULT_AGENT_TOKEN_FILE), token.as_bytes())?;
    write_private(
        &runtime.join(VAULT_AGENT_PORT_FILE),
        port.to_string().as_bytes(),
    )?;
    Ok(LoopbackBridge { listener, token })
}

#[cfg(not(unix))]
fn restrict_windows_owner_only(path: &Path) -> Result<(), RemoteLeaseError> {
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        let grant = format!("{user}:(F)");
        let status = std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &grant])
            .output()
            .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        if !status.status.success() {
            return Err(RemoteLeaseError::BrokerUnavailable);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, contents: &[u8]) -> Result<(), RemoteLeaseError> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path).map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
    restrict_windows_owner_only(path)
}

#[cfg(not(unix))]
async fn accept_loop_loopback(
    bridge: LoopbackBridge,
    surface: RemoteVaultAgentSurface,
    master: Arc<dyn MasterLeaseClient>,
) {
    let mut stopped = surface.shutdown.subscribe();
    loop {
        if *stopped.borrow() {
            break;
        }
        let accepted = tokio::select! {
            _ = stopped.changed() => break,
            accepted = bridge.listener.accept() => accepted,
        };
        let Ok((stream, peer)) = accepted else { break };
        // Loopback only: a listener bound to 127.0.0.1 can still be reached by any local process,
        // so the token below is what actually authorizes, and the address check keeps a stray
        // non-loopback route out of the decision entirely.
        if !peer.ip().is_loopback() {
            continue;
        }
        let broker = Arc::clone(&surface.broker);
        let master = Arc::clone(&master);
        let shutdown = Arc::clone(&surface.shutdown);
        let token = Arc::clone(&bridge.token);
        ferryx_foundation::task::spawn(async move {
            let (reader, writer) = stream.into_split();
            let _ = serve_stream(&broker, master, reader, writer, shutdown, Some(token)).await;
        });
    }
}

async fn write_reply<W>(writer: &mut W, reply: &Reply) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut bytes = serde_json::to_vec(reply).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Whether a frame is the `hello` that proves this boot's token.
///
/// The token is compared only against the `hello` frame, so a later frame cannot silently
/// authorize a connection that never presented it.
fn presents_token(line: &str, token: &str) -> bool {
    let Ok(envelope) = serde_json::from_str::<Envelope>(line) else {
        return false;
    };
    let Some(provided) = envelope
        .params
        .get("transport_token")
        .and_then(Value::as_str)
    else {
        return false;
    };
    envelope.method == METHOD_HELLO && constant_time_eq(provided.as_bytes(), token.as_bytes())
}

#[cfg(unix)]
async fn serve_connection(
    broker: &Arc<RemoteVaultBroker>,
    master: Arc<dyn MasterLeaseClient>,
    stream: tokio::net::UnixStream,
    shutdown: Arc<tokio::sync::watch::Sender<bool>>,
) -> std::io::Result<()> {
    verify_unix_peer(&stream, keyferryx_core::service::transport::current_uid())?;
    let (reader, writer) = stream.into_split();
    serve_stream(broker, master, reader, writer, shutdown, None).await
}

/// Serves one connection until the peer leaves or the surface stops.
///
/// Split from the socket type so one loop covers unix sockets and the Windows loopback bridge.
/// `token` is `None` where the transport already established the peer's identity (a unix socket
/// checked against the daemon's uid); where it is `Some`, the first frame must prove it before
/// any other method is dispatched.
async fn serve_stream<R, W>(
    broker: &Arc<RemoteVaultBroker>,
    master: Arc<dyn MasterLeaseClient>,
    reader: R,
    mut writer: W,
    shutdown: Arc<tokio::sync::watch::Sender<bool>>,
    token: Option<Arc<str>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut stopped = shutdown.subscribe();
    let mut authorized = token.is_none();
    loop {
        if *stopped.borrow() {
            return Ok(());
        }
        let line = tokio::select! {
            _ = stopped.changed() => return Ok(()),
            frame = read_frame(&mut reader, MAX_FRAME_BYTES) => match frame {
                Ok(line) => line,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(_) => return Ok(()),
            },
        };
        if !authorized {
            let expected = token.as_deref().unwrap_or_default();
            if presents_token(&line, expected) {
                authorized = true;
            } else {
                let refusal = reply_error(
                    String::new(),
                    "UNAUTHORIZED",
                    "transport token required".to_owned(),
                );
                write_reply(&mut writer, &refusal).await?;
                return Ok(());
            }
        }
        let reply = handle_line(broker, master.as_ref(), &line).await;
        write_reply(&mut writer, &reply).await?;
    }
}

async fn handle_line(
    broker: &Arc<RemoteVaultBroker>,
    master: &dyn MasterLeaseClient,
    line: &str,
) -> Reply {
    let envelope: Envelope = match serde_json::from_str(line) {
        Ok(envelope) => envelope,
        Err(error) => return reply_error(String::new(), "BAD_REQUEST", error.to_string()),
    };
    let id = envelope.id.clone();
    match dispatch(broker, master, &envelope).await {
        Ok(result) => Reply {
            id,
            result: Some(result),
            error: None,
        },
        Err(error) => reply_error(id, error.code(), error.to_string()),
    }
}

async fn dispatch(
    broker: &Arc<RemoteVaultBroker>,
    master: &dyn MasterLeaseClient,
    envelope: &Envelope,
) -> Result<Value, RemoteLeaseError> {
    match envelope.method.as_str() {
        METHOD_HELLO => Ok(json!({
            "version": "v1",
            "mode": "remote",
            "activeGrants": broker.active_grant_count(),
            "capabilities": [METHOD_LEASE_REQUEST, METHOD_EXEC, METHOD_STATUS],
        })),
        METHOD_STATUS => Ok(json!({ "activeGrants": broker.active_grant_count() })),
        METHOD_LEASE_REQUEST => request_lease(broker, master, &envelope.params).await,
        METHOD_EXEC => execute(broker, &envelope.params).await,
        _ => Err(RemoteLeaseError::Unsupported),
    }
}

async fn request_lease(
    broker: &Arc<RemoteVaultBroker>,
    master: &dyn MasterLeaseClient,
    params: &Value,
) -> Result<Value, RemoteLeaseError> {
    let mut request: VaultLeaseRequestV1 = serde_json::from_value(params.clone())
        .map_err(|_| RemoteLeaseError::InvalidRequest("invalid lease request".to_owned()))?;
    // The grant must be sealed to the key this broker opens with, whatever the agent sent.
    let (machine_id, attach_public_key) = broker.sealing_identity();
    machine_id.clone_into(&mut request.remote_machine_id);
    attach_public_key.clone_into(&mut request.remote_attach_pubkey_b64);
    if let Some(lease_id) = broker.lease_for_pin(&request.pin, &request.item) {
        return Ok(json!({
            "leaseId": lease_id,
            "expiresAt": broker.grant_expiry(&lease_id),
        }));
    }
    let grant = master.request_lease(&request).await?;
    let lease_id = broker.unseal_grant(&grant)?;
    broker.bind_pin(request.pin.clone(), request.item.clone(), lease_id);
    // The sealed payload is never echoed: the requester holds the unseal key, so returning it
    // would hand any same-uid reader the vault plaintext offline. The broker already holds the
    // unsealed value, and `exec` only needs the lease id.
    Ok(json!({
        "leaseId": lease_id,
        "expiresAt": grant.expires_at,
    }))
}

async fn execute(
    broker: &Arc<RemoteVaultBroker>,
    params: &Value,
) -> Result<Value, RemoteLeaseError> {
    let lease_id = params
        .get("leaseId")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| RemoteLeaseError::InvalidRequest("leaseId is required".to_owned()))?;
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or_else(|| RemoteLeaseError::InvalidRequest("cwd is required".to_owned()))?;
    let mut exec_params = std::collections::HashMap::new();
    if let Some(map) = params.get("params").and_then(Value::as_object) {
        for (key, value) in map {
            if let Some(text) = value.as_str() {
                exec_params.insert(key.clone(), text.to_owned());
            }
        }
    }
    let timeout = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .map(|millis| millis.min(MAX_EXEC_TIMEOUT_MS))
        .map(std::time::Duration::from_millis);
    let outcome = broker
        .execute_pinned(
            lease_id,
            PinnedExecInvocation {
                params: exec_params,
                cwd: std::path::PathBuf::from(cwd),
                timeout,
            },
        )
        .await?;
    serde_json::to_value(&outcome).map_err(|_| RemoteLeaseError::SealFailed)
}

fn reply_error(id: String, code: &str, message: String) -> Reply {
    Reply {
        id,
        result: None,
        error: Some(ErrorBody {
            code: code.to_owned(),
            message,
            timeout: None,
        }),
    }
}

#[cfg(unix)]
fn remove_stale_socket(path: &Path) -> Result<(), RemoteLeaseError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            if socket_is_live(path) {
                tracing::warn!(
                    path = %path.display(),
                    "A live vault agent socket is already served here; refusing to replace it"
                );
                return Err(RemoteLeaseError::BrokerUnavailable);
            }
            std::fs::remove_file(path).map_err(|_| RemoteLeaseError::BrokerUnavailable)
        }
        Ok(_) => Err(RemoteLeaseError::BrokerUnavailable),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(RemoteLeaseError::BrokerUnavailable),
    }
}

#[cfg(unix)]
fn socket_is_live(path: &Path) -> bool {
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::ConnectionRefused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt as _;

    /// Master that refuses every lease, so a transport test never needs a live vault.
    pub(super) struct DenyingMaster;

    #[async_trait::async_trait]
    impl MasterLeaseClient for DenyingMaster {
        async fn request_lease(
            &self,
            _request: &VaultLeaseRequestV1,
        ) -> Result<super::super::VaultLeaseGrantV1, RemoteLeaseError> {
            Err(RemoteLeaseError::Denied)
        }

        async fn revocations_since(
            &self,
            _after: u64,
            _epoch: Option<&str>,
        ) -> Result<super::super::RevocationPage, RemoteLeaseError> {
            Ok(super::super::RevocationPage {
                seq: 0,
                epoch: "test".to_owned(),
                truncated: false,
                frames: Vec::new(),
            })
        }
    }

    /// Master that records the request it was asked to seal, then refuses it.
    struct RecordingMaster(std::sync::Mutex<Option<VaultLeaseRequestV1>>);

    #[async_trait::async_trait]
    impl MasterLeaseClient for RecordingMaster {
        async fn request_lease(
            &self,
            request: &VaultLeaseRequestV1,
        ) -> Result<super::super::VaultLeaseGrantV1, RemoteLeaseError> {
            *self.0.lock().unwrap() = Some(request.clone());
            Err(RemoteLeaseError::Denied)
        }

        async fn revocations_since(
            &self,
            after: u64,
            epoch: Option<&str>,
        ) -> Result<super::super::RevocationPage, RemoteLeaseError> {
            DenyingMaster.revocations_since(after, epoch).await
        }
    }

    #[tokio::test]
    async fn a_lease_request_is_sealed_to_the_brokers_own_identity_not_the_agents_claim() {
        let dir = tempfile::tempdir().unwrap();
        let identity =
            ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir.path())
                .unwrap();
        let own_key = identity.public_key.clone();
        let broker = Arc::new(RemoteVaultBroker::new(
            identity,
            "remote-box-own".to_owned(),
        ));
        let master = RecordingMaster(std::sync::Mutex::new(None));
        let params = json!({
            "item": "00000000-0000-4000-8000-000000000001",
            "pin": "deploy",
            "reason": "agent claims another machine",
            "remoteMachineId": "someone-else",
            "remoteAttachPubkeyB64": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        });
        let error = request_lease(&broker, &master, &params).await.unwrap_err();
        assert_eq!(error, RemoteLeaseError::Denied);
        let sent = master.0.lock().unwrap().clone().expect("master was asked");
        assert_eq!(sent.remote_machine_id, "remote-box-own");
        assert_eq!(sent.remote_attach_pubkey_b64, own_key);
    }

    #[test]
    fn only_a_hello_carrying_the_boot_token_is_authorized() {
        let token = "boot-token-1";
        let authorized = json!({
            "id": "1",
            "method": "hello",
            "params": { "transport_token": token },
        })
        .to_string();
        assert!(presents_token(&authorized, token));
    }

    #[test]
    fn a_hello_without_the_token_or_a_later_frame_is_refused() {
        let token = "boot-token-1";
        for refused in [
            json!({ "id": "1", "method": "hello", "params": {} }).to_string(),
            json!({
                "id": "2",
                "method": "hello",
                "params": { "transport_token": "previous-boot" },
            })
            .to_string(),
            json!({
                "id": "3",
                "method": "exec",
                "params": { "transport_token": token },
            })
            .to_string(),
            "not json".to_owned(),
        ] {
            assert!(
                !presents_token(&refused, token),
                "must not authorize: {refused}"
            );
        }
    }

    #[tokio::test]
    async fn a_token_gated_stream_refuses_the_first_frame_that_is_not_the_hello() {
        let dir = tempfile::tempdir().unwrap();
        let broker = Arc::new(RemoteVaultBroker::new(
            ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir.path())
                .unwrap(),
            "remote-box-gate".to_owned(),
        ));
        let shutdown = Arc::new(tokio::sync::watch::channel(false).0);
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (mut client_read, mut client_write) = tokio::io::split(client_io);

        let served = tokio::spawn(async move {
            serve_stream(
                &broker,
                Arc::new(DenyingMaster),
                server_read,
                server_write,
                shutdown,
                Some(Arc::from("boot-token")),
            )
            .await
        });

        let frame = json!({
            "id": "1",
            "method": "status",
            "params": {},
        })
        .to_string();
        client_write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        BufReader::new(&mut client_read)
            .read_line(&mut reply)
            .await
            .unwrap();
        let reply: Reply = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(
            reply
                .error
                .expect("an unauthenticated frame must be refused")
                .code,
            "UNAUTHORIZED"
        );
        served.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_token_gated_stream_dispatches_after_the_hello_proves_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let broker = Arc::new(RemoteVaultBroker::new(
            ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir.path())
                .unwrap(),
            "remote-box-gate".to_owned(),
        ));
        let shutdown = Arc::new(tokio::sync::watch::channel(false).0);
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        let token: Arc<str> = Arc::from("boot-token");

        let served = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move {
                serve_stream(
                    &broker,
                    Arc::new(DenyingMaster),
                    server_read,
                    server_write,
                    shutdown,
                    Some(token),
                )
                .await
            }
        });

        let hello = json!({
            "id": "1",
            "method": "hello",
            "params": { "transport_token": "boot-token" },
        })
        .to_string();
        client_write
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        let mut first = String::new();
        BufReader::new(&mut client_read)
            .read_line(&mut first)
            .await
            .unwrap();
        let first: Reply = serde_json::from_str(first.trim()).unwrap();
        assert!(first.error.is_none(), "the hello itself is answered");
        assert_eq!(
            first.result.as_ref().unwrap()["mode"],
            "remote",
            "dispatch must run once the token is proven"
        );
        // Both split halves share one duplex, so dropping the write half alone leaves it open and
        // the server only ever sees idle frame timeouts. Shutting the write side is the EOF the
        // server ends on.
        client_write.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), served)
            .await
            .expect("the server must end once the client closes its write side")
            .unwrap()
            .unwrap();
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn the_loopback_bridge_publishes_the_token_before_the_port() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = bind_loopback(dir.path()).unwrap();
        let token_path = dir.path().join(VAULT_AGENT_TOKEN_FILE);
        let port_path = dir.path().join(VAULT_AGENT_PORT_FILE);
        let published = std::fs::read_to_string(&token_path).unwrap();
        assert_eq!(published, bridge.token.as_ref());
        let port = std::fs::read_to_string(&port_path).unwrap();
        assert_eq!(
            port.trim().parse::<u16>().unwrap(),
            bridge.listener.local_addr().unwrap().port()
        );
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn a_loopback_peer_without_the_token_gets_unauthorized_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = bind_loopback(dir.path()).unwrap();
        let port = bridge.listener.local_addr().unwrap().port();
        let broker = Arc::new(RemoteVaultBroker::new(
            ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir.path())
                .unwrap(),
            "remote-box-win".to_owned(),
        ));
        let master: Arc<dyn MasterLeaseClient> = Arc::new(DenyingMaster);
        let shutdown = Arc::new(tokio::sync::watch::channel(false).0);
        let token = Arc::clone(&bridge.token);
        let serving = {
            let broker = Arc::clone(&broker);
            let shutdown = Arc::clone(&shutdown);
            tokio::spawn(async move {
                let (stream, _) = bridge.listener.accept().await.unwrap();
                let (reader, writer) = stream.into_split();
                let _ = serve_stream(&broker, master, reader, writer, shutdown, Some(token)).await;
            })
        };

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let frame = json!({
            "id": "1",
            "method": "exec",
            "params": { "leaseId": Uuid::new_v4().to_string() },
        })
        .to_string();
        client
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        BufReader::new(&mut client)
            .read_line(&mut reply)
            .await
            .unwrap();
        let reply: Reply = serde_json::from_str(reply.trim()).unwrap();
        let error = reply
            .error
            .expect("an unauthenticated peer must get an error");
        assert_eq!(error.code, "UNAUTHORIZED");
        assert_eq!(broker.active_grant_count(), 0);
        serving.await.unwrap();
    }
}
