//! Remote-mode vault service: serves `vault-agent.sock` from a memory-only broker whose grants
//! come from a vault-owning master over the paired channel.
//!
//! A machine holding the vault writer lock serves that rendezvous from the in-process keyferryx
//! broker. This module covers the other case, and only when asked for by name through
//! [`VAULT_REMOTE_MASTER_ENV`].
//!
//! Remote mode is never inferred. Failing to take the writer lock is not evidence of being a
//! remote: it also happens when a second daemon on the same machine meets a live owner
//! (`BROKER_BUSY`), when the OS keystore is unavailable, and when the home is unreadable. Treating
//! any of those as remote would point a machine at another vault, so the explicit setting is the
//! only trigger.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::broker_host::VaultBrokerSlot;
use super::remote_lease::{
    MasterLeaseClient, RemoteLeaseError, RemoteVaultAgentSurface, RemoteVaultBroker,
};

/// How often a remote polls the master for revocations.
///
/// The plan's target is "revoked within 2 s", and a poll only lands on a boundary, so the interval
/// is set well under that to leave room for transport latency.
pub const REVOCATION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Environment variable naming the paired host that owns the vault for this daemon.
///
/// It is the only trigger for remote mode: a `paired_host` inventory host id, present or absent.
pub const VAULT_REMOTE_MASTER_ENV: &str = "FERRYX_VAULT_REMOTE_MASTER";

/// A running remote-mode vault service.
#[derive(Clone)]
pub struct RemoteVaultService {
    surface: RemoteVaultAgentSurface,
    revocations: Arc<tokio::task::JoinHandle<()>>,
}

impl RemoteVaultService {
    /// Starts the memory-only broker and its agent surface at this daemon's runtime directory.
    ///
    /// # Errors
    /// [`RemoteLeaseError::BrokerUnavailable`] when the agent socket cannot be bound or is not
    /// hosted on this platform. A caller that gets an error leaves the daemon on its other mode.
    pub async fn start(
        runtime: PathBuf,
        identity: ferryx_foundation::attach_identity::AttachIdentity,
        machine_id: String,
        master: Arc<dyn MasterLeaseClient>,
    ) -> Result<Self, RemoteLeaseError> {
        let broker = Arc::new(RemoteVaultBroker::new(identity, machine_id));
        let poller = Arc::clone(&master);
        let surface =
            RemoteVaultAgentSurface::start_in(&runtime, Arc::clone(&broker), master).await?;
        let watcher = surface.clone();
        let revocations = ferryx_foundation::task::spawn(async move {
            run_master_revocations(broker, poller, watcher).await
        });
        Ok(Self {
            surface,
            revocations: Arc::new(revocations),
        })
    }

    /// Unsealed grants currently held in memory.
    #[must_use]
    pub fn active_grant_count(&self) -> usize {
        self.surface.active_grant_count()
    }

    /// Resolves when this service has stopped serving, whether by [`Self::stop`] or because it
    /// could no longer prove revocation coverage.
    pub async fn stopping(&self) {
        self.surface.stopping().await;
    }

    /// Whether the agent surface is still accepting.
    #[must_use]
    pub fn is_serving(&self) -> bool {
        self.surface.is_serving()
    }

    /// Why this service stopped serving on its own, when it did.
    ///
    /// A surface that self-stops has lost revocation coverage; the daemon must be able to say so
    /// instead of reporting a socket that is simply gone.
    #[must_use]
    pub fn stop_reason(&self) -> Option<&'static str> {
        self.surface.stop_reason()
    }

    /// Stops serving: the agent socket stops accepting, its live connections end, and the
    /// revocation reader stops. Leaving the accept loop running would keep an `exec` surface
    /// alive after handover with revocations switched off, so the surface is shut down first.
    pub fn stop(&self) {
        self.revocations.abort();
        self.surface.shutdown();
    }
}

/// Applies master revocations until the surface stops.
///
/// A page that reports `truncated` means frames were dropped and can never be recovered, so the
/// whole surface stops rather than serving with a gap in its revocation history.
async fn run_master_revocations(
    broker: Arc<RemoteVaultBroker>,
    master: Arc<dyn MasterLeaseClient>,
    surface: RemoteVaultAgentSurface,
) {
    let cursor = AtomicU64::new(0);
    let epoch: Mutex<Option<String>> = Mutex::new(None);
    loop {
        let seen = epoch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match master
            .revocations_since(cursor.load(Ordering::Acquire), seen.as_deref())
            .await
        {
            Ok(page) => {
                if page.truncated {
                    // A miss cannot be repaired: the remote can never learn which leases the owner
                    // revoked while it was away. Serving on would honour exactly the grants the
                    // owner may have killed, so the surface stops and the owner re-pairs.
                    tracing::error!(
                        "Vault revocations are unrecoverable; stopping the remote lease surface"
                    );
                    surface.shutdown_unrecoverable("REVOCATION_COVERAGE_LOST");
                    return;
                }
                for frame in &page.frames {
                    broker.apply_revoke(&frame.revoke);
                }
                cursor.store(page.seq, Ordering::Release);
                *epoch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(page.epoch);
            }
            Err(error) => {
                tracing::warn!(%error, "Vault revocation poll failed");
            }
        }
        tokio::select! {
            () = surface.stopping() => return,
            () = tokio::time::sleep(REVOCATION_POLL_INTERVAL) => {}
        }
    }
}

/// Reads the configured master host id, treating blank as unset.
#[must_use]
pub fn remote_master_host() -> Option<String> {
    parse_master_host(std::env::var(VAULT_REMOTE_MASTER_ENV).ok())
}

fn parse_master_host(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Whether remote mode should be started, given a serving slot and a configured master.
///
/// Two independent refusals, and both must stay silent: a slot that already serves the agent
/// socket is the vault owner here (a remote surface would answer for a master this machine does
/// not defer to), and no configured master is the ordinary local install. The daemon calls this
/// before [`start_if_remote`] so a ready local broker never even reaches the identity load.
#[must_use]
pub fn should_start_remote(serves_agent_socket: bool, configured_master: Option<&str>) -> bool {
    if serves_agent_socket {
        return false;
    }
    configured_master.is_some_and(|host| !host.trim().is_empty())
}

/// Starts remote mode for this daemon when [`remote_master_host`] names a paired master.
///
/// Whether a start is attempted at all is [`should_start_remote`], the same decision the daemon
/// applies before calling this.
///
/// Returns `None` unless remote mode was asked for by name, and `None` when the named host is not
/// a paired machine-scope host, is this machine itself, is revoked, or the attach identity or agent
/// socket is unavailable. The daemon always keeps serving its other surfaces.
///
/// A started service is published into `slot`, so the slot reports it through
/// [`VaultBrokerSlot::is_remote`] and stops it with the rest of the broker on handover.
pub async fn start_if_remote(
    slot: Arc<VaultBrokerSlot>,
    paired_hosts: &ferryx_paired_host_runtime::service::PairedHostService,
) -> Option<RemoteVaultService> {
    // Not configured is the normal case and stays silent; anything past this point was asked for
    // and its failure must be visible, or a typo leaves a pane hanging with no explanation. A slot
    // that already serves the agent socket is silent for the same reason: the local broker owns
    // this vault, and a remote surface must never displace it.
    let configured = remote_master_host();
    if !should_start_remote(slot.serves_agent_socket().await, configured.as_deref()) {
        return None;
    }
    let host_id = configured?;
    // The key the master seals to is the one this machine paired with: the paired-host client
    // attach identity (`paired_host::secure_http::client_attach_public_key`, bound by the PIN
    // exchange or carried by the account grant), not the gateway's own attach identity. Both
    // identities are keystore/disk reads, so they load on the blocking pool.
    let loaded = ferryx_foundation::task::spawn_blocking(|| {
        let identity = ferryx_paired_host_runtime::secure_http::client_attach_dir()
            .map_err(|error| format!("attach identity: {}", error.code))
            .and_then(|dir| {
                ferryx_remote_core::attach_client::load_or_generate_client_attach_identity(&dir)
                    .map_err(|_| "attach identity: ATTACH_IDENTITY_UNAVAILABLE".to_owned())
            })?;
        let machine = ferryx_remote_core::auth::canonical_identity_dir()
            .map_err(|error| error.to_string())
            .and_then(|dir| {
                ferryx_remote_core::auth::load_or_generate_machine_identity(&dir)
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| format!("machine identity: {error}"))?;
        Ok::<_, String>((identity, machine))
    })
    .await;
    let (identity, machine) = match loaded {
        Ok(Ok(loaded)) => loaded,
        Ok(Err(error)) => {
            tracing::warn!(%error, "Remote vault mode could not load its identities");
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, "Remote vault mode identity load task failed");
            return None;
        }
    };
    let (master, sealed_to) = match super::remote_lease::PairedMasterLeaseClient::from_inventory(
        paired_hosts,
        &host_id,
        &machine.machine_id,
    )
    .await
    {
        Some(found) => found,
        None => {
            tracing::warn!(
                host = %host_id,
                "Remote vault master must be a paired, machine-scope host that is not this machine"
            );
            return None;
        }
    };
    match RemoteVaultService::start(
        ferryx_foundation::runtime_paths::get_runtime_dir(),
        identity,
        sealed_to,
        Arc::new(master),
    )
    .await
    {
        Ok(service) => {
            let watched = service.clone();
            let status_slot = Arc::clone(&slot);
            ferryx_foundation::task::spawn(async move {
                watched.stopping().await;
                match watched.stop_reason() {
                    Some(reason) => {
                        status_slot.set_remote_stop_reason(Some(reason.to_owned()));
                        tracing::error!(
                            reason,
                            "Remote vault mode stopped serving; the owner must re-pair this machine"
                        );
                    }
                    None => tracing::info!("Remote vault mode stopped serving"),
                }
            });
            slot.publish_remote(service.clone()).await;
            Some(service)
        }
        Err(error) => {
            tracing::warn!(%error, "Remote vault mode could not start; the daemon serves on");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_master_setting_is_not_remote_mode() {
        assert_eq!(parse_master_host(None), None);
        assert_eq!(parse_master_host(Some(String::new())), None);
        assert_eq!(parse_master_host(Some("   ".to_owned())), None);
        assert_eq!(parse_master_host(Some("\t\n".to_owned())), None);
    }

    #[test]
    fn a_named_master_is_trimmed_and_kept_verbatim() {
        assert_eq!(
            parse_master_host(Some("  host-a  ".to_owned())).as_deref(),
            Some("host-a")
        );
    }

    #[test]
    fn a_ready_local_broker_never_starts_remote_mode() {
        // The daemon's startup seam: the slot serves the agent socket because the local broker
        // holds the writer lock, so the configured master must not turn this machine into a
        // remote of somebody else's vault.
        assert!(!should_start_remote(true, Some("host-a")));
        assert!(!should_start_remote(true, None));
        // No local broker and no configured master is the ordinary local install: silent.
        assert!(!should_start_remote(false, None));
        assert!(!should_start_remote(false, Some("   ")));
        // Only a slot that serves nothing, with a master asked for by name, is remote mode.
        assert!(should_start_remote(false, Some("host-a")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_if_remote_leaves_a_serving_slot_alone() {
        // A slot that already publishes a remote surface serves the agent socket, so a second
        // call is a no-op instead of binding the socket again and stopping the first.
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let master = std::sync::Arc::new(ScriptedDenyingMaster);
        let service = RemoteVaultService::start(
            runtime,
            ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir.path())
                .unwrap(),
            "remote-box".to_owned(),
            master,
        )
        .await
        .expect("remote mode must start on a unix host");
        let slot = std::sync::Arc::new(VaultBrokerSlot::new());
        slot.publish_remote(service.clone()).await;
        assert!(slot.serves_agent_socket().await);

        let paired =
            ferryx_paired_host_runtime::service::PairedHostService::open(dir.path().join("paired"));
        assert!(
            start_if_remote(std::sync::Arc::clone(&slot), &paired)
                .await
                .is_none(),
            "a slot that already serves the agent socket must not start a second surface"
        );
        assert!(
            slot.is_remote().await,
            "the published surface keeps serving"
        );
        service.stop();
    }

    /// The configured master is process-global, so the tests that set it take turns.
    #[cfg(unix)]
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Sets `FERRYX_VAULT_REMOTE_MASTER` for one test and puts back whatever was there.
    #[cfg(unix)]
    struct MasterEnv(Option<std::ffi::OsString>);

    #[cfg(unix)]
    impl MasterEnv {
        fn set(value: &str) -> Self {
            let previous = std::env::var_os(VAULT_REMOTE_MASTER_ENV);
            std::env::set_var(VAULT_REMOTE_MASTER_ENV, value);
            Self(previous)
        }
    }

    #[cfg(unix)]
    impl Drop for MasterEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => std::env::set_var(VAULT_REMOTE_MASTER_ENV, previous),
                None => std::env::remove_var(VAULT_REMOTE_MASTER_ENV),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_configured_master_does_not_restart_a_serving_surface() {
        // The daemon's startup guard in `daemon::server` calls `start_if_remote` only while the
        // slot does not serve the agent socket, and `start_if_remote` refuses a serving slot
        // before it loads any identity. This exercises that second refusal through the real
        // function with `FERRYX_VAULT_REMOTE_MASTER` set, so "no master configured" cannot be
        // what keeps remote mode off.
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let service = RemoteVaultService::start(
            runtime,
            ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir.path())
                .unwrap(),
            "remote-box".to_owned(),
            std::sync::Arc::new(ScriptedDenyingMaster),
        )
        .await
        .expect("remote mode must start on a unix host");
        let slot = std::sync::Arc::new(VaultBrokerSlot::new());
        slot.publish_remote(service.clone()).await;
        assert!(
            slot.serves_agent_socket().await,
            "the serving slot is what the daemon startup guard checks"
        );

        let _master = MasterEnv::set("host-a");
        assert_eq!(remote_master_host().as_deref(), Some("host-a"));
        let paired =
            ferryx_paired_host_runtime::service::PairedHostService::open(dir.path().join("paired"));
        assert!(
            start_if_remote(std::sync::Arc::clone(&slot), &paired)
                .await
                .is_none(),
            "a configured master must not displace a slot that already serves the agent socket"
        );
        assert!(
            slot.is_remote().await,
            "the surface that already served is the one still published"
        );
        service.stop();
    }

    #[cfg(unix)]
    struct ScriptedDenyingMaster;

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl MasterLeaseClient for ScriptedDenyingMaster {
        async fn request_lease(
            &self,
            _request: &super::super::remote_lease::VaultLeaseRequestV1,
        ) -> Result<super::super::remote_lease::VaultLeaseGrantV1, RemoteLeaseError> {
            Err(RemoteLeaseError::Denied)
        }

        async fn revocations_since(
            &self,
            _after: u64,
            _epoch: Option<&str>,
        ) -> Result<super::super::remote_lease::RevocationPage, RemoteLeaseError> {
            Ok(super::super::remote_lease::RevocationPage {
                seq: 0,
                epoch: "test-ring".to_owned(),
                truncated: false,
                frames: Vec::new(),
            })
        }
    }
}
