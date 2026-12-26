//! Remote-mode scoping and trust-boundary tests.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::remote_lease::{
    MasterLeaseClient, RemoteLeaseError, RemoteVaultBroker, RevocationPage, VaultLeaseGrantV1,
    VaultLeaseRequestV1,
};
use super::remote_service::RemoteVaultService;
use super::VaultBrokerSlot;

struct CountingMaster(AtomicU64);

#[async_trait::async_trait]
impl MasterLeaseClient for CountingMaster {
    async fn request_lease(
        &self,
        _request: &VaultLeaseRequestV1,
    ) -> Result<VaultLeaseGrantV1, RemoteLeaseError> {
        Err(RemoteLeaseError::Denied)
    }

    async fn revocations_since(
        &self,
        _after: u64,
        _epoch: Option<&str>,
    ) -> Result<RevocationPage, RemoteLeaseError> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(RevocationPage {
            seq: 0,
            epoch: "test-ring".to_owned(),
            truncated: false,
            frames: Vec::new(),
        })
    }
}

fn attach_identity(dir: &std::path::Path) -> ferryx_foundation::attach_identity::AttachIdentity {
    ferryx_foundation::attach_identity::load_or_generate_attach_identity(dir).unwrap()
}

fn vault_busy_status() -> super::VaultBrokerStatus {
    super::VaultBrokerStatus {
        ready: false,
        code: Some(super::VaultBrokerErrorCode::BrokerBusy),
        writer_epoch: 0,
        remote_stop_reason: None,
    }
}

#[tokio::test]
async fn a_busy_writer_lock_never_becomes_remote_mode() {
    let slot = VaultBrokerSlot::new();
    assert!(!slot.serves_agent_socket().await);
    slot.publish_unavailable(vault_busy_status()).await;
    assert!(
        !slot.serves_agent_socket().await,
        "BROKER_BUSY must not be read as remote mode"
    );
    assert!(!slot.is_remote().await);
    assert!(!slot.is_ready());
}

#[tokio::test]
async fn remote_mode_does_not_claim_vault_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::create_dir_all(dir.path().join("home")).unwrap();
    let identity_dir = dir.path().join("home");
    let master = Arc::new(CountingMaster(AtomicU64::new(0)));
    let Ok(service) = RemoteVaultService::start(
        runtime,
        attach_identity(&identity_dir),
        "remote-box".to_owned(),
        master,
    )
    .await
    else {
        return;
    };
    let slot = VaultBrokerSlot::new();
    slot.publish_remote(service).await;
    assert!(slot.is_remote().await);
    assert!(
        !slot.is_ready(),
        "a remote must never advertise the writer lock it does not hold"
    );
    slot.stop().await;
    assert!(!slot.is_remote().await);
}

#[tokio::test]
async fn a_remote_broker_starts_with_no_grants_and_no_disk_state() {
    let dir = tempfile::tempdir().unwrap();
    let broker = RemoteVaultBroker::new(attach_identity(dir.path()), "remote-box".to_owned());
    assert_eq!(broker.active_grant_count(), 0);
    assert!(!dir.path().join("vault.db").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_remote_mode_stops_the_agent_socket_and_drops_grants() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    let master = Arc::new(CountingMaster(AtomicU64::new(0)));
    let service = RemoteVaultService::start(
        runtime.clone(),
        attach_identity(dir.path()),
        "remote-box".to_owned(),
        master,
    )
    .await
    .expect("remote mode must start on a unix host");
    let socket = runtime.join(super::VAULT_AGENT_SOCKET_FILE);
    assert!(socket.exists(), "remote mode must serve the agent socket");
    let stopping = service.stopping();
    service.stop();
    tokio::time::timeout(std::time::Duration::from_secs(5), stopping)
        .await
        .expect("stop must signal the shutdown the surface watches");
    assert!(
        std::os::unix::net::UnixStream::connect(&socket).is_err(),
        "a stopped remote must not keep accepting agent requests"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_truncated_revocation_page_stops_serving_instead_of_running_blind() {
    struct TruncatingMaster;

    #[async_trait::async_trait]
    impl MasterLeaseClient for TruncatingMaster {
        async fn request_lease(
            &self,
            _request: &VaultLeaseRequestV1,
        ) -> Result<VaultLeaseGrantV1, RemoteLeaseError> {
            Err(RemoteLeaseError::Denied)
        }

        async fn revocations_since(
            &self,
            _after: u64,
            _epoch: Option<&str>,
        ) -> Result<RevocationPage, RemoteLeaseError> {
            Ok(RevocationPage {
                seq: 9,
                epoch: "ring-b".to_owned(),
                truncated: true,
                frames: Vec::new(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    let service = RemoteVaultService::start(
        runtime.clone(),
        attach_identity(dir.path()),
        "remote-box".to_owned(),
        Arc::new(TruncatingMaster),
    )
    .await
    .expect("remote mode must start on a unix host");
    let socket = runtime.join(super::VAULT_AGENT_SOCKET_FILE);
    assert!(socket.exists());
    tokio::time::timeout(std::time::Duration::from_secs(5), service.stopping())
        .await
        .expect("a remote that cannot prove revocation coverage must stop serving");
    assert_eq!(
        service.stop_reason(),
        Some("REVOCATION_COVERAGE_LOST"),
        "the daemon must be able to tell the owner why it stopped, not just that it did"
    );
    assert!(
        std::os::unix::net::UnixStream::connect(&socket).is_err(),
        "the stopped remote must not still accept agent connections"
    );
    service.stop();
}
