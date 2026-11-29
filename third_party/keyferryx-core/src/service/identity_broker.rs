//! Broker identity loading with a persistent device id and a CI-friendly fallback.

use std::path::Path;
use std::sync::Arc;

use crate::identity::{DeviceId, FileStore, IdentityError, IdentityStore, KeyringStore};

const DEVICE_ID_FILE: &str = "device.id";

/// Chooses the keyring when available, falling back to the home directory file store.
///
/// # Errors
/// Returns identity or filesystem errors when no usable store can be opened.
pub fn identity_store(home: &Path) -> Result<Arc<dyn IdentityStore + Send + Sync>, IdentityError> {
    let keyring: Arc<dyn IdentityStore + Send + Sync> = Arc::new(KeyringStore);
    if cfg!(target_os = "linux") || std::env::var_os("KEYFERRYX_ALLOW_FILE_IDENTITY").is_some() {
        match FileStore::new(home) {
            Ok(file) => Ok(Arc::new(file)),
            Err(error) => {
                if keyring.load(DeviceId::new()).is_err() {
                    return Err(error);
                }
                Ok(keyring)
            }
        }
    } else {
        Ok(keyring)
    }
}

/// Loads or creates the device id stored under the broker home.
///
/// # Errors
/// Returns malformed-id or filesystem errors.
pub fn device_id(home: &Path) -> Result<DeviceId, IdentityError> {
    let path = home.join(DEVICE_ID_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => text
            .trim()
            .parse()
            .map_err(|_| IdentityError::InvalidSecret),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let id = DeviceId::new();
            std::fs::write(path, id.to_string())?;
            Ok(id)
        }
        Err(error) => Err(IdentityError::Io(error)),
    }
}
