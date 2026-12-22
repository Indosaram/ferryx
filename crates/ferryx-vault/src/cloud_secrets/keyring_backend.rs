//! OS-keyring backend for legacy cloud provider entries.
//!
//! Entries use service `ferryx.cloud.provider` and account
//! `ferryx.cloud.provider.<provider>`, the name [`super::legacy_account`] produces.
//!
//! The platform credential store is available on macOS, which is the only platform where this
//! repository writes such an entry today. Elsewhere the backend reports "absent" rather than
//! guessing at a keyring implementation, and `--cleanup` refuses instead of reporting a cleanup
//! that did not happen.

// Only the macOS branch below resolves the legacy account name.
#[cfg(target_os = "macos")]
use super::legacy_account;
use super::KeyringBackend;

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
        #[cfg(target_os = "macos")]
        {
            use security_framework::passwords::delete_generic_password;
            delete_generic_password(super::LEGACY_KEYRING_SERVICE, &legacy_account(provider))
                .map_err(|error| error.to_string())
        }
        #[cfg(not(target_os = "macos"))]
        {
            // An entry this platform never wrote cannot be cleaned up; say so instead of
            // counting a no-op as success.
            let _ = provider;
            Err("the legacy cloud keyring entry exists only on macOS".to_owned())
        }
    }
}
