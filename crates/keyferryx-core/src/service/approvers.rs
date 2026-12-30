//! Phones and other clients that may answer approvals but hold no vault data.
//!
//! An approver is only a signing key the owner accepted on this machine. It cannot open the store,
//! take part in sync or change settings.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use uuid::Uuid;

use crate::audit::Event;
use crate::identity::DeviceId;
use crate::presence::PresenceMethod;
use crate::store::ItemId;

use super::broker::{now_secs, Broker, BrokerError};
use super::owner::ProvidedItem;
use super::protocol::{
    approval_request_digest, ApprovalInfo, ApprovalKind, ApprovalOutcome, RemoteAttestation,
};
use super::signed_row;

const APPROVERS_KEY: &str = "remote_approvers";
const MAX_APPROVERS: usize = 32;
const MAX_LABEL_CHARS: usize = 80;

/// One client whose signature the owner accepts as an approval.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Approver {
    /// Identifier the client puts in its attestations.
    pub id: String,
    /// Name shown to the owner.
    pub label: String,
    /// Ed25519 public key.
    #[serde(with = "crate::store::b64_32")]
    pub ed25519_pub: [u8; 32],
    /// When the owner accepted it, as Unix seconds.
    pub added_at: i64,
}

impl Broker {
    /// Lists accepted approvers.
    ///
    /// # Errors
    /// Returns store failures.
    pub fn owner_approvers_list(&self) -> Result<Vec<Approver>, BrokerError> {
        // An untrusted row accepts nobody.
        Ok(signed_row::load(&self.store()?, &self.identity, APPROVERS_KEY).unwrap_or_default())
    }

    /// Accepts a client's signing key after presence. The same id replaces its earlier key.
    ///
    /// # Errors
    /// Returns validation, presence or store failures.
    pub fn owner_approver_add(
        &self,
        id: &str,
        label: &str,
        ed25519_pub: [u8; 32],
    ) -> Result<(), BrokerError> {
        let id = id
            .parse::<DeviceId>()
            .map_err(|_| BrokerError::BadRequest("invalid approver id".to_owned()))?
            .to_string();
        let label = label.trim();
        let printable = !label.chars().any(char::is_control);
        if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS || !printable {
            return Err(BrokerError::BadRequest("invalid approver name".to_owned()));
        }
        ed25519_dalek::VerifyingKey::from_bytes(&ed25519_pub)
            .ok()
            .filter(|key| !key.is_weak())
            .ok_or_else(|| BrokerError::BadRequest("invalid approver key".to_owned()))?;
        let method = self.confirm_owner(&format!("let \"{label}\" approve vault requests"))?;
        let mut approvers = self.owner_approvers_list()?;
        approvers.retain(|approver| approver.id != id);
        if approvers.len() >= MAX_APPROVERS {
            return Err(BrokerError::BadRequest("too many approvers".to_owned()));
        }
        approvers.push(Approver {
            id: id.clone(),
            label: label.to_owned(),
            ed25519_pub,
            added_at: now_secs(),
        });
        signed_row::save(
            &mut self.store()?,
            &self.identity,
            APPROVERS_KEY,
            &approvers,
        )?;
        self.record(
            Event::DeviceAdded,
            "owner",
            None,
            None,
            Some(format!("approver:{id}")),
            Some(super::broker::confirmation_method(method).to_owned()),
        )
    }

    /// Stops accepting a client's approvals. Narrowing access needs no presence.
    ///
    /// # Errors
    /// Returns store or audit failures.
    pub fn owner_approver_remove(&self, id: &str) -> Result<bool, BrokerError> {
        let mut approvers = self.owner_approvers_list()?;
        let before = approvers.len();
        approvers.retain(|approver| approver.id != id);
        if approvers.len() == before {
            return Ok(false);
        }
        signed_row::save(
            &mut self.store()?,
            &self.identity,
            APPROVERS_KEY,
            &approvers,
        )?;
        self.record(
            Event::DeviceRevoked,
            "owner",
            None,
            None,
            Some(format!("approver:{id}")),
            None,
        )?;
        Ok(true)
    }

    /// Verifies that `attestation` answers exactly the pending request `info` and was signed by
    /// an enrolled vault device or an accepted approver.
    pub(super) fn verify_attestation(
        &self,
        info: &ApprovalInfo,
        attestation: &RemoteAttestation,
    ) -> Result<(), BrokerError> {
        let expected = approval_request_digest(info);
        if attestation.approval_id != info.id
            || !bool::from(
                attestation
                    .request_digest
                    .as_slice()
                    .ct_eq(expected.as_slice()),
            )
        {
            self.record_denied(
                Event::Rejected,
                &info.principal,
                info.item_id.clone(),
                None,
                "attestation_digest_mismatch",
            )?;
            return Err(BrokerError::Denied);
        }
        let verified = self
            .attestation_key(&attestation.signer_device_id)
            .and_then(|key| {
                let signature = ed25519_dalek::Signature::from_slice(&attestation.signature)
                    .map_err(|_| BrokerError::Unauthorized)?;
                key.verify_strict(&attestation.preimage(), &signature)
                    .map_err(|_| BrokerError::Unauthorized)
            });
        if let Err(error) = verified {
            self.record_denied(
                Event::Rejected,
                &info.principal,
                info.item_id.clone(),
                None,
                "attestation_signature_invalid",
            )?;
            return Err(error);
        }
        Ok(())
    }

    fn attestation_key(&self, signer: &str) -> Result<ed25519_dalek::VerifyingKey, BrokerError> {
        let id = signer
            .parse::<DeviceId>()
            .map_err(|_| BrokerError::Unauthorized)?;
        if id == self.device_id() {
            return Err(BrokerError::Unauthorized);
        }
        // A known vault device is judged as one, so revoking it cannot be undone by an approver
        // row that reuses its id.
        let device = self.store()?.get_device(id)?;
        let bytes = match device {
            Some(device) if device.revoked_at.is_none() => device.ed25519_pub,
            Some(_) => return Err(BrokerError::Unauthorized),
            None => {
                self.owner_approvers_list()?
                    .into_iter()
                    .find(|approver| approver.id == signer)
                    .ok_or(BrokerError::Unauthorized)?
                    .ed25519_pub
            }
        };
        ed25519_dalek::VerifyingKey::from_bytes(&bytes).map_err(|_| BrokerError::Unauthorized)
    }

    /// Registers the item a remote approver entered for a pending need. `item_json` is the exact
    /// text the signature covers, in the form `need.fulfill` accepts.
    ///
    /// # Errors
    /// Returns a bad request for an unknown need or item, and `Denied`/`Unauthorized` when the
    /// attestation does not cover it.
    pub fn owner_need_fulfill_attested(
        &self,
        approval_id: Uuid,
        item_json: &str,
        attestation: &RemoteAttestation,
    ) -> Result<ItemId, BrokerError> {
        let info = self
            .owner_approvals_list()?
            .into_iter()
            .find(|info| info.id == approval_id && matches!(info.kind, ApprovalKind::Need(_)))
            .ok_or_else(|| BrokerError::BadRequest("unknown need".to_owned()))?;
        self.verify_attestation(&info, attestation)?;
        let digest: [u8; 32] = Sha256::digest(item_json.as_bytes()).into();
        if attestation.item_digest != Some(digest) {
            return Err(BrokerError::Denied);
        }
        let provided = super::owner::parse_provided(&serde_json::from_str(item_json)?)?;
        let method = PresenceMethod::RemoteAttested;
        let id = match provided {
            ProvidedItem::Existing(id) => {
                self.store()?.get(&id)?;
                id
            }
            ProvidedItem::New(new) => self.add_confirmed(&new.0, new.1, method)?,
        };
        super::agent::resolve_approval(
            self,
            approval_id,
            Ok(ApprovalOutcome::Provided(id.clone())),
        )?;
        Ok(id)
    }
}
