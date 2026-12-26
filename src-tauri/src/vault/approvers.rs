//! Phones that ask to answer this machine's vault approvals.
//!
//! A request only shows up in the vault settings; the phone counts after the owner accepts it there
//! with an OS presence check, which stores its key in the broker.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use keyferryx_core::service::Broker;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::owner_ipc::{OwnerError, OwnerResult};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

/// Sent to the desktop when the waiting list changes.
pub const VAULT_APPROVER_REQUESTS_EVENT: &str = "vault-approver-requests-changed";
const MAX_WAITING: usize = 8;

/// One phone waiting for the owner's decision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApproverRequest {
    pub id: String,
    pub label: String,
    /// Ed25519 public key, unpadded URL-safe base64.
    pub public_key: String,
}

impl ApproverRequest {
    /// Eight characters both screens show, so the owner can tell it is their own phone.
    #[must_use]
    pub fn code(&self) -> String {
        let digest = Sha256::digest(self.public_key.as_bytes());
        format!(
            "{:02x}{:02x}-{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        )
    }

    fn is_valid(&self) -> bool {
        self.id.parse::<keyferryx_core::identity::DeviceId>().is_ok()
            && !self.label.trim().is_empty()
            && self.label.chars().count() <= 80
            && !self.label.chars().any(char::is_control)
            && URL_SAFE_NO_PAD
                .decode(&self.public_key)
                .is_ok_and(|key| key.len() == 32)
    }
}

/// Phones waiting for the owner, newest last.
#[derive(Debug, Default)]
pub struct ApproverRequests(Vec<ApproverRequest>);

impl ApproverRequests {
    /// Records a request. The same phone replaces its earlier one; the oldest leaves a full list.
    pub fn push(&mut self, request: ApproverRequest) -> Result<(), IpcError> {
        if !request.is_valid() {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "invalid approver request",
            ));
        }
        self.0.retain(|waiting| waiting.id != request.id);
        if self.0.len() >= MAX_WAITING {
            self.0.remove(0);
        }
        self.0.push(request);
        Ok(())
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<ApproverRequest> {
        self.0.iter().find(|request| request.id == id).cloned()
    }

    pub fn remove(&mut self, id: &str) {
        self.0.retain(|request| request.id != id);
    }

    #[must_use]
    pub fn to_value(&self) -> Value {
        self.0
            .iter()
            .map(|request| {
                json!({
                    "id": request.id,
                    "label": request.label,
                    "code": request.code(),
                })
            })
            .collect()
    }
}

/// Accepts a waiting phone. The broker asks the owner before it stores the key.
pub(super) fn accept(broker: &Broker, request: &ApproverRequest) -> OwnerResult {
    let key = URL_SAFE_NO_PAD
        .decode(&request.public_key)
        .ok()
        .and_then(|key| <[u8; 32]>::try_from(key).ok())
        .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidArgument, "invalid approver key"))?;
    broker
        .owner_approver_add(&request.id, &request.label, key)
        .map_err(|error| broker_error(&error))?;
    Ok(json!({ "ok": true }))
}

/// Keeps the broker's stable code; its message never reaches a remote client.
pub(crate) fn broker_error(error: &keyferryx_core::service::BrokerError) -> OwnerError {
    let code = keyferryx_core::service::error_code(error);
    IpcError::new(
        IpcErrorCode::from_code_str(code),
        "the vault refused this request",
    )
    .into()
}

/// One line naming who asks and for what, for notifications. It never names the item's value, and
/// the item itself only when the agent supplied its title.
#[must_use]
pub fn describe(approval: &Value) -> String {
    let who = approval
        .get("principal")
        .and_then(Value::as_str)
        .unwrap_or("An agent");
    let text = |pointer: &str| approval.pointer(pointer).and_then(Value::as_str);
    match text("/kind/kind") {
        Some("need") => format!(
            "{who} needs {}",
            text("/kind/title").unwrap_or("a secret")
        ),
        Some("register_agent") => format!("{who} asks to register with the vault"),
        _ => format!("{who} asks to use a secret"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(seed: u8) -> ApproverRequest {
        ApproverRequest {
            id: uuid::Uuid::new_v4().to_string(),
            label: format!("Phone {seed}"),
            public_key: URL_SAFE_NO_PAD.encode([seed; 32]),
        }
    }

    #[test]
    fn the_waiting_list_is_bounded_and_keeps_one_entry_per_phone() {
        let mut waiting = ApproverRequests::default();
        let first = request(0);
        waiting.push(first.clone()).unwrap();
        let mut renamed = first.clone();
        renamed.label = "Renamed".into();
        waiting.push(renamed.clone()).unwrap();
        assert_eq!(waiting.get(&first.id), Some(renamed));
        for seed in 1..=8 {
            waiting.push(request(seed)).unwrap();
        }
        assert_eq!(waiting.get(&first.id), None);
        assert_eq!(waiting.to_value().as_array().unwrap().len(), MAX_WAITING);

        let mut bad = request(9);
        bad.public_key = "short".into();
        assert!(waiting.push(bad).is_err());
    }
}
