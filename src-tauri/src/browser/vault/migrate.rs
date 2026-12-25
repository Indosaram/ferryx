use std::path::Path;

pub use ferryx_browser::browser::vault::migrate::*;

use super::keystore::KeyStore;
use super::owner_client::DaemonOwner;
use super::store::VaultError;

/// Opens the running daemon broker's store, migrating `<legacy_dir>/vault.json` into it first.
///
/// An unreachable broker is an error (`Unavailable`), not a fallback, so the next call retries.
pub fn open_or_migrate(
    legacy_dir: &Path,
    legacy_keystore: &dyn KeyStore,
) -> Result<MigrationOutcome, VaultError> {
    open_or_migrate_with_owner(legacy_dir, Box::new(DaemonOwner::new()), legacy_keystore)
}
