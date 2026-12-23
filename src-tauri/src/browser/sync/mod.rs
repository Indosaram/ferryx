//! End-to-end encrypted browser sync: bookmarks and folders, history, open Spaces and tabs, and
//! browser settings. Saved passwords sync through the vault's own device sync
//! (`vault::device_sync`) and are not handled here; cookies and extensions are not synced.
//! `docs/browser/SYNC.md` is the design document.
//!
//! * [`crypto`]: the per-account sync key, record AEAD, recovery secret.
//! * [`model`] / [`merge`]: plaintext record shapes and the merge rules.
//! * [`state`]: this device's cursor, mirror and settings clocks.
//! * [`transport`]: the account service client, the vault key broker, the local key slot.
//! * [`engine`]: one sync cycle; [`keys`]: turning sync on, joining, recovery, reset.
//!
//! Everything here blocks (SQLite, keystore, HTTP through a runtime handle): call it through
//! `crate::ipc::run_blocking`.

pub use ferryx_browser::browser::sync::crypto;
pub mod engine;
pub mod keys;
pub use ferryx_browser::browser::sync::merge;
pub use ferryx_browser::browser::sync::model;
pub mod state;
pub mod transport;

#[cfg(test)]
mod e2e_tests;

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

use crate::browser::library::BrowserLibrary;

pub use transport::{KeyBroker, KeySlot, SyncServer};

/// Every dependency one sync operation needs. Tests build it from in-process fakes and a real
/// in-process account server.
#[derive(Clone)]
pub struct SyncContext {
    pub data_dir: PathBuf,
    pub library: Arc<BrowserLibrary>,
    pub server: Arc<dyn SyncServer>,
    pub broker: Arc<dyn KeyBroker>,
    pub key_slot: Arc<dyn KeySlot>,
}

impl SyncContext {
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        state::SyncState::default_path(&self.data_dir)
    }

    /// # Errors
    /// [`SyncError::Local`] when the state database cannot be opened.
    pub fn state(&self) -> Result<state::SyncState, SyncError> {
        state::SyncState::open(&self.state_path())
    }
}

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
    pub(crate) fn local(error: impl std::fmt::Display) -> Self {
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
