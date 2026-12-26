//! Native pairing orchestration. Only the daemon constructs this authority.

use super::inventory::InventoryError;
use ferryx_paired_host::ClientError;
use serde::Deserialize;
use serde::Serialize;

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MigrationRequest {
    pub relay_origin: String,
    pub machine_id: String,
    pub display_label: String,
    pub device_token: Secret,
}

/// Redeems an account grant end-to-end encrypted: the relay only allocates the opaque
/// session (with the account session token) and never sees the exchange or the token.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RedeemGrantRequest {
    pub relay_origin: String,
    pub machine_id: String,
    pub display_label: String,
    pub pairing_token: Secret,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
    pub account_session_token: Secret,
}

/// The account signed out, or another session replaced it, before or while a grant issued to its
/// session was redeemed.
pub const ACCOUNT_SESSION_ENDED: &str = "ACCOUNT_SESSION_ENDED";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

impl ServiceError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
            retryable: None,
        }
    }
    pub fn with_details(mut self, details: Option<serde_json::Value>) -> Self {
        self.details = details.map(Box::new);
        self
    }
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }
    pub fn unavailable() -> Self {
        InventoryError::Unavailable.into()
    }
    pub fn invalid() -> Self {
        InventoryError::InvalidInput.into()
    }
    pub fn account_session_ended() -> Self {
        Self::new(
            ACCOUNT_SESSION_ENDED,
            "the account session ended or was replaced while this host was being paired",
        )
    }
}

impl From<InventoryError> for ServiceError {
    fn from(error: InventoryError) -> Self {
        let (code, retryable) = match error {
            InventoryError::InvalidInput => ("PAIRED_HOST_INVALID_INPUT", false),
            InventoryError::StaleGeneration => ("PAIRED_HOST_STALE_GENERATION", true),
            InventoryError::Unauthorized => ("PAIRED_HOST_UNAUTHORIZED", false),
            InventoryError::MigrationPending => ("PAIRED_HOST_MIGRATION_PENDING", false),
            InventoryError::InsecureRelay => ("PAIRED_HOST_INSECURE_RELAY", false),
            _ => ("PAIRED_HOST_UNAVAILABLE", true),
        };
        Self {
            code: code.into(),
            message: error.to_string(),
            details: None,
            retryable: Some(retryable),
        }
    }
}

impl From<ServiceError> for ClientError {
    fn from(e: ServiceError) -> Self {
        Self::local(&e.code)
    }
}
impl From<super::inventory::InventoryError> for ClientError {
    fn from(e: super::inventory::InventoryError) -> Self {
        ServiceError::from(e).into()
    }
}

pub type Result<T> = std::result::Result<T, ServiceError>;
