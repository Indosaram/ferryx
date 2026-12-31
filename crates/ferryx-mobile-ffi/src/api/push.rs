//! The seal key of encrypted alerts.

use crate::push_seal;
use crate::runtime::run_blocking;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum PushKeyError {
    #[error("the push grant identifier is not valid")]
    InvalidGrant,
    /// The shared Keychain group (iOS) or the app's key store (Android) refused.
    #[error("{message}")]
    StoreFailed { message: String },
}

/// The key the machine seals the alerts of `grant` with, in base64url. It is made on first use and
/// kept where the notification extension (iOS) and the push service (Android) read it.
#[uniffi::export]
pub async fn ensure_push_seal_key(grant: String) -> Result<String, PushKeyError> {
    run_blocking(move || {
        push_seal::validate_grant(&grant).map_err(|_| PushKeyError::InvalidGrant)?;
        push_seal::ensure_push_seal_key(&grant)
            .map_err(|message| PushKeyError::StoreFailed { message })
    })
    .await
}
