//! Hosts without a biometric secret store (desktop builds of the mobile crate, simulators of
//! other platforms). Every operation refuses with `BIOMETRIC_UNAVAILABLE`; there is deliberately
//! no file or memory fallback.
use zeroize::Zeroizing;

use super::{BiometricError, BiometricSecretBackend, UnlockPrompt};

pub struct UnsupportedBackend;

impl BiometricSecretBackend for UnsupportedBackend {
    fn list_names(&self) -> Result<Vec<String>, BiometricError> {
        Err(BiometricError::Unavailable)
    }

    fn save_secret(&self, _name: &str, _value: &[u8]) -> Result<(), BiometricError> {
        Err(BiometricError::Unavailable)
    }

    fn delete_secret(&self, _name: &str) -> Result<(), BiometricError> {
        Err(BiometricError::Unavailable)
    }

    fn read_for_sealing(
        &self,
        _name: &str,
        _prompt: &UnlockPrompt<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, BiometricError> {
        Err(BiometricError::Unavailable)
    }
}
