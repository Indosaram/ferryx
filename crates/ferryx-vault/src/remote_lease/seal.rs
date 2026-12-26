//! Domain-separated X25519 + ChaCha20Poly1305 sealing for remote vault leases.

use std::fmt;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use keyferryx_core::lease::Purpose;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use ferryx_foundation::attach_identity::AttachIdentity;
use ferryx_remote_core::sealed_offer::{open_with_aad, seal_with_aad};

use super::RemoteLeaseError;

/// Domain-separation prefix for remote vault lease AEAD associated data.
pub const LEASE_SEAL_PREFIX: &str = "ferryx-vault-lease-v1";

/// Plaintext payload sealed inside [`super::VaultLeaseGrantV1::sealed_payload_b64`].
///
/// The seal is the capability: it authenticates the master and binds the payload to this
/// machine's attach key, so no bearer token is carried or needed. `secret_value` is zeroized on
/// drop and redacted from `Debug`.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SealedLeasePayload {
    pub lease_id: Uuid,
    pub item_id: Uuid,
    pub principal: String,
    pub remote_machine_id: String,
    pub secret_value: String,
    pub item_title: String,
    pub purpose: Purpose,
    pub expires_at: i64,
    pub max_uses: u32,
}

impl Drop for SealedLeasePayload {
    fn drop(&mut self) {
        self.secret_value.zeroize();
    }
}

impl fmt::Debug for SealedLeasePayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SealedLeasePayload")
            .field("lease_id", &self.lease_id)
            .field("item_id", &self.item_id)
            .field("principal", &self.principal)
            .field("remote_machine_id", &self.remote_machine_id)
            .field("secret_value", &"[REDACTED]")
            .field("item_title", &self.item_title)
            .field("expires_at", &self.expires_at)
            .field("max_uses", &self.max_uses)
            .finish_non_exhaustive()
    }
}

fn lease_aad(remote_machine_id: &str, lease_id: Uuid) -> String {
    format!("{LEASE_SEAL_PREFIX}:{remote_machine_id}:{lease_id}")
}

/// Seals `payload` to `recipient_attach_pubkey_b64` under the domain-separated lease AAD.
///
/// # Errors
/// Returns [`RemoteLeaseError::SealFailed`] if the key is invalid or encryption fails.
pub fn seal_lease_payload(
    recipient_attach_pubkey_b64: &str,
    remote_machine_id: &str,
    payload: &SealedLeasePayload,
) -> Result<String, RemoteLeaseError> {
    if remote_machine_id.trim().is_empty() || payload.remote_machine_id != remote_machine_id {
        return Err(RemoteLeaseError::SealFailed);
    }
    let plaintext =
        Zeroizing::new(serde_json::to_vec(payload).map_err(|_| RemoteLeaseError::SealFailed)?);
    let aad = lease_aad(remote_machine_id, payload.lease_id);
    let sealed = seal_with_aad(recipient_attach_pubkey_b64, &aad, &plaintext)
        .map_err(|_| RemoteLeaseError::SealFailed)?;
    Ok(STANDARD.encode(sealed))
}

/// Opens a base64 sealed payload with the remote machine's X25519 attach identity.
///
/// # Errors
/// Returns [`RemoteLeaseError::UnsealFailed`] on wrong key, tamper, or context mismatch.
pub fn open_lease_payload(
    recipient_attach_identity: &AttachIdentity,
    remote_machine_id: &str,
    lease_id: Uuid,
    sealed_payload_b64: &str,
) -> Result<SealedLeasePayload, RemoteLeaseError> {
    let sealed = STANDARD
        .decode(sealed_payload_b64)
        .map_err(|_| RemoteLeaseError::UnsealFailed)?;
    let aad = lease_aad(remote_machine_id, lease_id);
    let plaintext = Zeroizing::new(
        open_with_aad(recipient_attach_identity, &aad, &sealed)
            .map_err(|_| RemoteLeaseError::UnsealFailed)?,
    );
    let payload: SealedLeasePayload =
        serde_json::from_slice(&plaintext).map_err(|_| RemoteLeaseError::UnsealFailed)?;
    if payload.lease_id != lease_id || payload.remote_machine_id != remote_machine_id {
        return Err(RemoteLeaseError::UnsealFailed);
    }
    Ok(payload)
}
