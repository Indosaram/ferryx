//! Remote-side lease acquisition: ask the vault-owning master for a sealed grant.
//!
//! The remote machine never holds `vault.db` or the master's keystore key. It sends
//! [`VaultLeaseRequestV1`] over the existing paired-host channel as the `VaultLeaseRequest`
//! operation (`POST /api/v1/vault/lease`) and receives a grant sealed to this machine's attach
//! public key.

use async_trait::async_trait;

use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_paired_host_runtime::client::{
    MachineClient, Operation, OperationRequest, OperationResult,
};

use super::{RemoteLeaseError, RevocationPage, VaultLeaseGrantV1, VaultLeaseRequestV1};

#[async_trait]
pub trait MasterLeaseClient: Send + Sync {
    async fn request_lease(
        &self,
        request: &VaultLeaseRequestV1,
    ) -> Result<VaultLeaseGrantV1, RemoteLeaseError>;

    async fn revocations_since(
        &self,
        after: u64,
        epoch: Option<&str>,
    ) -> Result<RevocationPage, RemoteLeaseError>;
}

pub struct PairedMasterLeaseClient {
    client: MachineClient,
    service: ferryx_paired_host_runtime::service::PairedHostService,
    host_id: String,
    generation: Epoch,
}

impl PairedMasterLeaseClient {
    #[must_use]
    pub fn new(
        client: MachineClient,
        service: ferryx_paired_host_runtime::service::PairedHostService,
        host_id: String,
        generation: Epoch,
    ) -> Self {
        Self {
            client,
            service,
            host_id,
            generation,
        }
    }

    pub async fn from_inventory(
        service: &ferryx_paired_host_runtime::service::PairedHostService,
        host_id: &str,
        local_machine_id: &str,
    ) -> Option<(PairedMasterLeaseClient, String)> {
        let view = service
            .list()
            .await
            .ok()?
            .into_iter()
            .find(|view| view.host_id == host_id)?;
        if view.grant_scope != ferryx_paired_host_runtime::inventory::GrantScope::Machine
            || view.machine_id == local_machine_id
            || view.auth_status != ferryx_paired_host_runtime::inventory::AuthStatus::Paired
        {
            return None;
        }
        // The master seals grants to the identity it issued this machine: the device id it
        // recorded at pairing (an account grant names the enrolled machine id instead, and then
        // records it as that device's id too). A PIN-paired master knows no other name for it.
        let sealed_to = view
            .device_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| local_machine_id.to_owned());
        Some((
            Self {
                client: MachineClient::new(),
                service: service.clone(),
                host_id: view.host_id,
                generation: view.generation,
            },
            sealed_to,
        ))
    }
}

#[async_trait]
impl MasterLeaseClient for PairedMasterLeaseClient {
    async fn request_lease(
        &self,
        request: &VaultLeaseRequestV1,
    ) -> Result<VaultLeaseGrantV1, RemoteLeaseError> {
        let response = self
            .client
            .execute(
                &self.service,
                OperationRequest {
                    host_id: self.host_id.clone(),
                    generation: self.generation,
                    operation: Operation::VaultLeaseRequest {
                        request: request.clone(),
                    },
                },
            )
            .await
            .map_err(|error| RemoteLeaseError::from_master_code(&error.code))?;
        match response.result {
            OperationResult::VaultLeaseGrant(grant) => Ok(grant),
            _ => Err(RemoteLeaseError::BrokerUnavailable),
        }
    }

    async fn revocations_since(
        &self,
        after: u64,
        epoch: Option<&str>,
    ) -> Result<RevocationPage, RemoteLeaseError> {
        let response = self
            .client
            .execute(
                &self.service,
                OperationRequest {
                    host_id: self.host_id.clone(),
                    generation: self.generation,
                    operation: Operation::VaultRevocationPage {
                        after,
                        epoch: epoch.map(str::to_owned),
                    },
                },
            )
            .await
            .map_err(|_| RemoteLeaseError::BrokerUnavailable)?;
        match response.result {
            OperationResult::VaultRevocationPage(page) => Ok(page),
            _ => Err(RemoteLeaseError::BrokerUnavailable),
        }
    }
}
