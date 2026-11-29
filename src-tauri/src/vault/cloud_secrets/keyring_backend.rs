//! OS-keyring backend for legacy cloud provider entries.
//!
//! Entries use service `ferryx.cloud.provider` and account `<provider>`.
//! Only an explicit migration `--cleanup` calls `delete`.
//!
//! Legacy entries came from the desktop build on macOS, which is where the
//! platform credential store is available without a separate daemon. On other
//! platforms the backend reports unsupported rather than guessing at a local
//! keyring implementation.

use super::KeyringBackend;
#[cfg(target_os = "macos")]
use super::legacy_account;

/// Uses the platform credential store where one is pinned in this crate.
pub struct OsKeyring;

impl KeyringBackend for OsKeyring {
    fn get(&self, provider: &str) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            use security_framework::passwords::get_generic_password;
            get_generic_password(super::LEGACY_KEYRING_SERVICE, &legacy_account(provider))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = provider;
            None
        }
    }

    fn delete(&self, provider: &str) -> Result<(), String> {
        #[cfg(not(target_os = "macos"))]
        let _ = provider;
        #[cfg(target_os = "macos")]
        {
            use security_framework::passwords::delete_generic_password;
            delete_generic_password(super::LEGACY_KEYRING_SERVICE, &legacy_account(provider))
                .map_err(|error| error.to_string())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("legacy keyring cleanup is supported only on macOS".to_owned())
        }
    }
}
