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
    let keyring = Arc::new(AclRecording::new());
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

/// Keystore decorator that records the access policy applied at creation.
///
/// The marker is written only when this process actually creates the item, so
/// `Status::acl_degraded` reflects how the stored identity was protected rather
/// than how this platform behaves in general.
struct AclRecording {
    inner: KeyringStore,
    applied: std::sync::Mutex<Option<crate::identity::AclStrength>>,
}
impl AclRecording {
    fn new() -> Self {
        Self {
            inner: KeyringStore,
            applied: std::sync::Mutex::new(None),
        }
    }
}
impl IdentityStore for AclRecording {
    fn load(&self, device: DeviceId) -> Result<Option<crate::identity::Secret>, IdentityError> {
        self.inner.load(device)
    }

    fn store(
        &self,
        device: DeviceId,
        secret: &crate::identity::Secret,
    ) -> Result<(), IdentityError> {
        let strength = self.inner.create(device, secret)?;
        if let Ok(mut applied) = self.applied.lock() {
            *applied = Some(strength);
        }
        Ok(())
    }

    fn applied_acl(&self) -> Option<crate::identity::AclStrength> {
        self.applied.lock().ok().and_then(|applied| *applied)
    }

    fn delete(&self, device: DeviceId) -> Result<(), IdentityError> {
        self.inner.delete(device)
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
