//! Plaintext shapes, merge rules, record crypto, device state and failures of browser sync. The
//! account client, the vault key broker and the sync cycle live in the app crate.

pub mod crypto;
pub mod hlc;
pub mod merge;
pub mod model;
pub mod rank;
pub mod shared_merge;
pub mod state;

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::Serialize;
use serde_json::json;

/// Typed sync failures. `code()` is the structured code the UI branches on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    #[error("sign in to your Ferryx account to use sync")]
    NotSignedIn,
    #[error("sync is off on this device")]
    Disabled,
    #[error("this device does not have the sync key yet")]
    NeedsKey,
    #[error("the account's sync key changed or sync was turned off on another device")]
    KeyChanged,
    #[error("this device signed in to a different account")]
    AccountChanged,
    #[error("the recovery secret is not valid")]
    InvalidRecoverySecret,
    #[error("the recovery secret belongs to a different sync key")]
    RecoveryMismatch,
    #[error("records changed on the server while uploading")]
    Conflict,
    #[error("sync storage for this account is full")]
    QuotaExceeded,
    #[error("the vault is not available: {0}")]
    Vault(String),
    #[error("the sync server refused the request ({code}): {message}")]
    Server {
        status: u16,
        code: String,
        message: String,
    },
    #[error("the sync server could not be reached: {0}")]
    Network(String),
    #[error("local sync storage failed: {0}")]
    Local(String),
}

impl SyncError {
    pub fn local(error: impl std::fmt::Display) -> Self {
        Self::Local(error.to_string())
    }

    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::NotSignedIn => "SYNC_NOT_SIGNED_IN",
            Self::Disabled => "SYNC_DISABLED",
            Self::NeedsKey => "SYNC_NEEDS_KEY",
            Self::KeyChanged => "SYNC_KEY_CHANGED",
            Self::AccountChanged => "SYNC_ACCOUNT_CHANGED",
            Self::InvalidRecoverySecret => "SYNC_INVALID_RECOVERY_SECRET",
            Self::RecoveryMismatch => "SYNC_RECOVERY_MISMATCH",
            Self::Conflict => "SYNC_CONFLICT",
            Self::QuotaExceeded => "SYNC_QUOTA_EXCEEDED",
            Self::Vault(_) => "SYNC_VAULT_UNAVAILABLE",
            Self::Server { code, .. } => code,
            Self::Network(_) => "SYNC_NETWORK",
            Self::Local(_) => "SYNC_LOCAL_STORAGE",
        }
    }

    /// Whether retrying later can help (network, server, conflict), as opposed to a state the
    /// user must fix (key, account, sign-in).
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Network(_) | Self::Conflict | Self::Local(_) | Self::Vault(_) => true,
            Self::Server { status, .. } => *status >= 500 || *status == 429,
            _ => false,
        }
    }
}

impl From<SyncError> for IpcError {
    fn from(error: SyncError) -> Self {
        IpcError::new(
            IpcErrorCode::Custom(error.code().to_string()),
            error.to_string(),
        )
        .with_details(json!({ "transient": error.is_transient() }))
    }
}

/// What one cycle did, for the status line and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub pulled: usize,
    pub uploaded: usize,
    pub undecryptable: usize,
    pub conflicts_retried: usize,
    pub bookmarks_changed: bool,
    pub history_changed: bool,
    pub settings_changed: bool,
    pub tabs_changed: bool,
    pub keys_shared: usize,
    /// Why sharing the key with vault devices was skipped, when it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_share_error: Option<String>,
}

#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
