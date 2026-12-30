//! Broker state kept in store meta under this device's signature.
//!
//! The store file is writable by any process of the owner's user, so a row that widens access is
//! trusted only when this device signed it. A same-user writer can still restore an older signed
//! row; this is integrity, not rollback protection.

use ed25519_dalek::Signature;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::identity::Identity;
use crate::store::Store;

use super::broker::BrokerError;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    device_id: String,
    body: String,
    sig: String,
}

fn preimage(key: &str, device_id: &str, body: &str) -> Vec<u8> {
    ["keyferryx-signed-row-v1", key, device_id, body]
        .join("\0")
        .into_bytes()
}

/// Loads one row. `None` means it exists but cannot be trusted.
pub(super) fn load<T: DeserializeOwned + Default>(
    store: &Store<'_>,
    identity: &Identity,
    key: &str,
) -> Option<T> {
    let Some(bytes) = store.get_meta(key).ok()? else {
        return Some(T::default());
    };
    let row: Envelope = serde_json::from_slice(&bytes).ok()?;
    if row.device_id != identity.device_id().to_string() {
        return None;
    }
    identity
        .verifying_key()
        .verify_strict(
            &preimage(key, &row.device_id, &row.body),
            &row.sig.parse::<Signature>().ok()?,
        )
        .ok()?;
    serde_json::from_str(&row.body).ok()
}

/// Signs and stores one row.
///
/// # Errors
/// Returns serialization or store failures.
pub(super) fn save<T: Serialize>(
    store: &mut Store<'_>,
    identity: &Identity,
    key: &str,
    value: &T,
) -> Result<(), BrokerError> {
    let device_id = identity.device_id().to_string();
    let body = serde_json::to_string(value)?;
    let sig = identity.sign(&preimage(key, &device_id, &body)).to_string();
    let bytes = serde_json::to_vec(&Envelope {
        device_id,
        body,
        sig,
    })?;
    Ok(store.set_meta(key, &bytes)?)
}
