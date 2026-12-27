//! The account attach client: every new attach path runs one handshake here before any gateway
//! plaintext exists, so anything in between - the relay above all - carries ciphertext only.

use std::path::Path;

pub use ferryx_attach_core::client::attach_opaque_session;
use ferryx_foundation::attach_identity::{load_or_generate_attach_identity, AttachIdentity};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AttachSession {
    pub session_id: String,
    pub machine_id: String,
    pub machine_attach_public_key: String,
    pub enrollment_epoch: String,
    pub relay_origin: String,
}

pub fn load_or_generate_client_attach_identity(base_dir: &Path) -> Result<AttachIdentity, String> {
    load_or_generate_attach_identity(base_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    #[test]
    fn a_client_attach_identity_round_trips_through_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_generate_client_attach_identity(dir.path()).expect("generate");
        let second = load_or_generate_client_attach_identity(dir.path()).expect("load");
        assert_eq!(first.public_key, second.public_key);
        assert_eq!(first.private_key, second.private_key);
        assert_eq!(STANDARD.decode(&first.private_key).unwrap().len(), 32);
    }
}
