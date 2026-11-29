//! Signed envelope persistence in `meta.policy`.
//!
//! A damaged envelope, signature, or TOML payload always degrades to an empty
//! policy and emits an integrity event for the broker to audit. The envelope
//! also carries a monotonic `revision` so an older-but-validly-signed policy can
//! never be replayed over a newer one.
use std::str::FromStr;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use super::parse::parse_policy;
use super::{Policy, PolicyError, PolicyIntegrityEvent};
use crate::{identity::Identity, store::Store};

/// Domain separator: a policy signature can never be replayed as another type.
const PREIMAGE_DOMAIN: &[u8] = b"keyferryx-policy-v1\0";
/// Envelope schema version carried in the signed preimage.
const POLICY_VERSION: u32 = 1;
/// Metadata key holding the signed envelope.
const POLICY_KEY: &str = "policy";
/// Metadata key holding the stored anti-rollback floor.
const MIN_REVISION_KEY: &str = "policy_min_revision";
/// Width of the big-endian revision stored under [`MIN_REVISION_KEY`].
const REVISION_WIDTH: usize = size_of::<u64>();

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedPolicy {
    version: u32,
    revision: u64,
    toml: String,
    sig: String,
}
impl SignedPolicy {
    /// Canonical, domain-separated preimage binding version, revision and text.
    ///
    /// Without the revision in the preimage, anyone holding an older signed
    /// envelope could restore it and silently widen the policy.
    fn preimage(version: u32, revision: u64, toml: &str) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            PREIMAGE_DOMAIN.len() + size_of::<u32>() + REVISION_WIDTH + toml.len(),
        );
        bytes.extend_from_slice(PREIMAGE_DOMAIN);
        bytes.extend_from_slice(&version.to_be_bytes());
        bytes.extend_from_slice(&revision.to_be_bytes());
        bytes.extend_from_slice(toml.as_bytes());
        bytes
    }
}

/// Validates, signs and atomically stores a policy for the given device.
///
/// The stored revision is always one past the highest revision this store has
/// ever accepted or demanded, so the sequence is monotonic even after damage.
///
/// # Errors
/// Returns [`PolicyError::InvalidPolicy`] before any write on invalid input,
/// [`PolicyError::Envelope`] on revision overflow, and [`PolicyError::Store`]
/// when reading or writing the database fails.
pub fn apply_policy_toml(
    store: &mut Store<'_>,
    identity: &Identity,
    toml: &str,
) -> Result<Policy, PolicyError> {
    let parsed = parse_policy(toml)?;
    let revision = next_revision(store)?;
    let sig = identity
        .sign(&SignedPolicy::preimage(POLICY_VERSION, revision, toml))
        .to_string();
    let envelope = SignedPolicy {
        version: POLICY_VERSION,
        revision,
        toml: toml.into(),
        sig,
    };
    let bytes =
        serde_json::to_vec(&envelope).map_err(|error| PolicyError::Envelope(error.to_string()))?;
    store.set_meta(POLICY_KEY, &bytes)?;
    store.set_meta(MIN_REVISION_KEY, &revision.to_be_bytes())?;
    Ok(parsed)
}

/// Reads and verifies a stored policy with no extra caller floor.
pub fn load_policy(
    store: &Store<'_>,
    verifying_key: VerifyingKey,
) -> (Policy, Option<PolicyIntegrityEvent>) {
    load_policy_with_min_revision(store, verifying_key, 0)
}

/// Reads a policy, also enforcing the caller's own anti-rollback floor.
///
/// The effective floor is `max(min_revision, stored_floor)`: the broker's floor
/// survives a database whose `policy_min_revision` row was deleted, and the
/// stored floor stops even a caller that forgot to pass one.
pub fn load_policy_with_min_revision(
    store: &Store<'_>,
    verifying_key: VerifyingKey,
    min_revision: u64,
) -> (Policy, Option<PolicyIntegrityEvent>) {
    let empty = Policy::empty();
    let stored_floor = match stored_min_revision(store) {
        Ok(floor) => floor,
        Err(()) => return (empty, Some(PolicyIntegrityEvent::MalformedEnvelope)),
    };
    let required_min = min_revision.max(stored_floor);
    let bytes = match store.get_meta(POLICY_KEY) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return (empty, None),
        Err(_) => return (empty, Some(PolicyIntegrityEvent::MalformedEnvelope)),
    };
    let envelope: SignedPolicy = match serde_json::from_slice::<SignedPolicy>(&bytes) {
        Ok(envelope) if envelope.version == POLICY_VERSION => envelope,
        _ => return (empty, Some(PolicyIntegrityEvent::MalformedEnvelope)),
    };
    if envelope.revision < required_min {
        return (
            empty,
            Some(PolicyIntegrityEvent::Rollback {
                found: envelope.revision,
                expected_min: required_min,
            }),
        );
    }
    let signature = match Signature::from_str(&envelope.sig) {
        Ok(signature) => signature,
        Err(_) => return (empty, Some(PolicyIntegrityEvent::BadSignature)),
    };
    let preimage = SignedPolicy::preimage(envelope.version, envelope.revision, &envelope.toml);
    if verifying_key.verify(&preimage, &signature).is_err() {
        return (empty, Some(PolicyIntegrityEvent::BadSignature));
    }
    match parse_policy(&envelope.toml) {
        Ok(policy) => (policy, None),
        Err(_) => (empty, Some(PolicyIntegrityEvent::InvalidPolicy)),
    }
}

/// Highest revision seen in the stored envelope, ignoring damage.
fn stored_revision(store: &Store<'_>) -> Option<u64> {
    let bytes = store.get_meta(POLICY_KEY).ok().flatten()?;
    let envelope: SignedPolicy = serde_json::from_slice(&bytes).ok()?;
    Some(envelope.revision)
}

/// Stored anti-rollback floor; `Err(())` means the row exists but is unusable.
fn stored_min_revision(store: &Store<'_>) -> Result<u64, ()> {
    match store.get_meta(MIN_REVISION_KEY) {
        Ok(Some(bytes)) => <[u8; REVISION_WIDTH]>::try_from(bytes.as_slice())
            .map(u64::from_be_bytes)
            .map_err(|_| ()),
        Ok(None) => Ok(0),
        Err(_) => Err(()),
    }
}

/// One past the highest revision the store knows about.
///
/// A damaged floor is an error, never zero: silently restarting the sequence at
/// 1 would let an attacker who corrupts the floor and the envelope reset the
/// counter, then replay any older signed envelope against the fresh floor.
fn next_revision(store: &Store<'_>) -> Result<u64, PolicyError> {
    let stored = stored_min_revision(store)
        .map_err(|()| PolicyError::Envelope("stored policy revision floor is damaged".into()))?;
    let envelope = stored_revision(store).unwrap_or(0);
    stored
        .max(envelope)
        .checked_add(1)
        .ok_or_else(|| PolicyError::Envelope("policy revision overflow".into()))
}
