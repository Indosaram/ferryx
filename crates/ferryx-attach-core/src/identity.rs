//! The X25519 static key a device or machine presents in the attach handshake, and its JSON form.
//! Persistence is the caller's: this module never touches the filesystem.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachIdentity {
    pub public_key: String,
    pub private_key: String,
}

impl std::fmt::Debug for AttachIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttachIdentity")
            .field("public_key", &self.public_key)
            .field("private_key", &"[REDACTED]")
            .finish()
    }
}

/// A fresh keypair from the OS CSPRNG, both halves standard base64.
pub fn generate_attach_identity() -> AttachIdentity {
    let secret = StaticSecret::random_from_rng(OsRng);
    let public = PublicKey::from(&secret);
    AttachIdentity {
        public_key: STANDARD.encode(public.as_bytes()),
        private_key: STANDARD.encode(secret.to_bytes()),
    }
}

/// Parses a stored identity and refuses one whose public key is not derived from its private key.
pub fn parse_attach_identity(bytes: &[u8]) -> Result<AttachIdentity, String> {
    let identity: AttachIdentity =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let secret_bytes = decode_key(&identity.private_key)?;
    let public_bytes = decode_key(&identity.public_key)?;
    let secret = StaticSecret::from(secret_bytes);
    let derived = PublicKey::from(&secret);
    if derived.as_bytes() != &public_bytes {
        return Err("public key does not match private key".into());
    }
    Ok(identity)
}

/// The JSON bytes [`parse_attach_identity`] reads back.
pub fn serialize_attach_identity(identity: &AttachIdentity) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(identity).map_err(|error| error.to_string())
}

fn decode_key(value: &str) -> Result<[u8; 32], String> {
    let bytes = STANDARD
        .decode(value)
        .map_err(|error| format!("invalid key encoding: {error}"))?;
    bytes
        .try_into()
        .map_err(|_| "key must be 32 bytes".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_round_trips_and_a_mismatched_pair_is_refused() {
        let identity = generate_attach_identity();
        let bytes = serialize_attach_identity(&identity).expect("serialize");
        assert_eq!(parse_attach_identity(&bytes).expect("parse"), identity);

        let other = generate_attach_identity();
        let mixed = AttachIdentity {
            public_key: other.public_key,
            private_key: identity.private_key,
        };
        let bytes = serialize_attach_identity(&mixed).expect("serialize");
        assert!(parse_attach_identity(&bytes).is_err());
        assert!(parse_attach_identity(b"{not-json").is_err());
    }
}
