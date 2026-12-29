//! Signed agent-capability map.
//!
//! Capability tokens are bearer secrets: the agent presents one in `hello` and
//! the broker resolves it to a principal. That mapping decides which signed
//! allow rules apply, so it is authorization state and cannot live in a table a
//! same-UID file writer can rewrite. The map is stored as an Ed25519 envelope
//! bound to the broker device; a missing signature or a foreign device id fails
//! closed and the caller refuses to resolve any token.
//!
//! # Trust boundary
//!
//! The revision is included in the signature so a *single envelope* cannot be
//! replaced by an older signed one while the broker is running. The floor is a
//! local best-effort hint, not durable rollback protection: a same-UID writer
//! can restore an older envelope together with an older floor in `vault.db`.
//! Durable rollback resistance needs monotonic state outside attacker-writable
//! files (for example an append-only signed log in the OS keystore); until that
//! exists, do not claim anti-rollback protection for this map.
use std::collections::BTreeMap;

use ed25519_dalek::Signature;
use serde::{Deserialize, Serialize};

use crate::identity::Identity;
use crate::store::{Store, StoreError};

/// Domain separator: a capability signature can never be replayed as another type.
const PREIMAGE_DOMAIN: &[u8] = b"keyferryx-agent-capabilities-v1\0";
/// Envelope schema version carried in the signed preimage.
const CAPABILITY_VERSION: u32 = 1;
/// Metadata key holding the signed envelope.
pub const CAPABILITY_KEY: &str = "agent_capabilities";
/// Metadata key holding the best-effort revision hint.
const MIN_REVISION_KEY: &str = "agent_capabilities_min_revision";
/// Width of the big-endian revision stored under [`MIN_REVISION_KEY`].
const REVISION_WIDTH: usize = size_of::<u64>();
/// Highest revision this module will write or honour.
///
/// A legitimate save advances the counter by exactly one, so reaching this value
/// would take 2^62 mints. A hint or envelope above it cannot come from a real
/// save; treating it as usable would let one 8-byte write make every later
/// [`save`] fail and leave the owner with no repair path.
const MAX_REVISION: u64 = 1 << 62;
/// Why a stored capability map was refused.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CapabilityIntegrityEvent {
    /// The envelope was absent when a local hint demanded one, or unparsable.
    #[error("capability map envelope is malformed")]
    MalformedEnvelope,
    /// The envelope was signed by a different device.
    #[error("capability map was not signed by this device")]
    ForeignDevice,
    /// The signature did not verify against the broker key.
    #[error("capability map signature is invalid")]
    BadSignature,
    /// The envelope revision is below the local revision hint.
    #[error("capability map revision behind local hint: found {found}, expected at least {expected_min}")]
    RevisionBehindHint { found: u64, expected_min: u64 },
    /// The store could not be read or written.
    #[error("capability map storage failed: {0}")]
    Store(String),
}

/// Digest -> principal mapping. Deserialized only from a verified envelope.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityMap {
    /// SHA-256 hex of a capability token mapped to the principal it names.
    #[serde(default)]
    pub entries: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedCapabilities {
    version: u32,
    revision: u64,
    device_id: String,
    entries: BTreeMap<String, String>,
    sig: String,
}

impl SignedCapabilities {
    /// Canonical, domain-separated preimage binding version, revision, device and entries.
    ///
    /// The revision and device id are inside the signature so an envelope from
    /// another device, or a modified revision, cannot be passed off as current.
    /// The floor itself remains attacker-writable; see the module docs.
    fn preimage(
        version: u32,
        revision: u64,
        device_id: &str,
        entries: &BTreeMap<String, String>,
    ) -> Result<Vec<u8>, CapabilityIntegrityEvent> {
        let body =
            serde_json::to_vec(entries).map_err(|_| CapabilityIntegrityEvent::MalformedEnvelope)?;
        let mut bytes = Vec::with_capacity(
            PREIMAGE_DOMAIN.len()
                + size_of::<u32>()
                + REVISION_WIDTH
                + device_id.len()
                + body.len()
                + 1,
        );
        bytes.extend_from_slice(PREIMAGE_DOMAIN);
        bytes.extend_from_slice(&version.to_be_bytes());
        bytes.extend_from_slice(&revision.to_be_bytes());
        bytes.extend_from_slice(device_id.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }
}

/// Best-effort local revision hint; `None` means the row exists but is unusable.
///
/// `None` is deliberately distinct from `Some(0)`: a missing row is a fresh store,
/// while a damaged row is evidence someone wrote something we cannot interpret.
/// [`load`] refuses the map in that case; [`save`] is allowed to overwrite it
/// because writing a new hint and envelope is the repair. A hint above
/// [`MAX_REVISION`] is damage for the same reason: no save could have written it,
/// and honouring it would make the counter impossible to advance past.
fn stored_min_revision(store: &Store<'_>) -> Option<u64> {
    match store.get_meta(MIN_REVISION_KEY) {
        Ok(Some(bytes)) => <[u8; REVISION_WIDTH]>::try_from(bytes.as_slice())
            .map(u64::from_be_bytes)
            .ok()
            .filter(|hint| *hint <= MAX_REVISION),
        Ok(None) => Some(0),
        Err(_) => None,
    }
}

/// Reads, parses and verifies the stored envelope, ignoring the revision floor.
///
/// Split out so [`save`] can learn the current revision without also inheriting the
/// floor check, and so that every revision this module acts on has been verified:
/// the `revision` inside an envelope that does not verify is attacker-chosen and
/// must never advance or block the local counter.
///
/// # Errors
/// Returns the integrity event that made the envelope unusable.
fn decode(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<Option<(u64, CapabilityMap)>, CapabilityIntegrityEvent> {
    let bytes = match store.get_meta(CAPABILITY_KEY) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) => return Err(CapabilityIntegrityEvent::Store(error.to_string())),
    };
    let envelope: SignedCapabilities =
        serde_json::from_slice(&bytes).map_err(|_| CapabilityIntegrityEvent::MalformedEnvelope)?;
    if envelope.version != CAPABILITY_VERSION {
        return Err(CapabilityIntegrityEvent::MalformedEnvelope);
    }
    if envelope.device_id != identity.device_id().to_string() {
        return Err(CapabilityIntegrityEvent::ForeignDevice);
    }
    let signature = envelope
        .sig
        .parse::<Signature>()
        .map_err(|_| CapabilityIntegrityEvent::BadSignature)?;
    let preimage = SignedCapabilities::preimage(
        envelope.version,
        envelope.revision,
        &envelope.device_id,
        &envelope.entries,
    )?;
    identity
        .verifying_key()
        .verify_strict(&preimage, &signature)
        .map_err(|_| CapabilityIntegrityEvent::BadSignature)?;
    Ok(Some((
        envelope.revision,
        CapabilityMap {
            entries: envelope.entries,
        },
    )))
}

/// Loads and verifies the capability map for `identity`.
///
/// # Errors
/// Returns the integrity event that made the stored map unusable. A store with
/// no envelope and no hint is an empty map, not a failure.
pub fn load(
    store: &Store<'_>,
    identity: &Identity,
) -> Result<CapabilityMap, CapabilityIntegrityEvent> {
    let stored_floor =
        stored_min_revision(store).ok_or(CapabilityIntegrityEvent::MalformedEnvelope)?;
    let Some((revision, map)) = decode(store, identity)? else {
        return if stored_floor == 0 {
            Ok(CapabilityMap::default())
        } else {
            Err(CapabilityIntegrityEvent::MalformedEnvelope)
        };
    };
    if revision < stored_floor {
        return Err(CapabilityIntegrityEvent::RevisionBehindHint {
            found: revision,
            expected_min: stored_floor,
        });
    }
    Ok(map)
}

/// Reads the map for an owner mutation that is about to rewrite it.
///
/// The owner surface must be able to repair a damaged row: if minting reused
/// [`load`], one corrupted byte would leave no way to mint or revoke a capability
/// without editing `vault.db` by hand. Damage therefore yields an empty map plus
/// the event to audit, never a partially trusted one. The caller replaces the row
/// with a freshly signed envelope, so the outcome is fewer tokens (access shrinks),
/// which is the safe direction.
#[must_use]
pub fn load_for_owner_repair(
    store: &Store<'_>,
    identity: &Identity,
) -> (CapabilityMap, Option<CapabilityIntegrityEvent>) {
    match load(store, identity) {
        Ok(map) => (map, None),
        Err(event) => (CapabilityMap::default(), Some(event)),
    }
}

/// Signs and stores `map`, advancing the revision past every revision this store
/// can still prove and past the local hint.
///
/// The revision is one past `max(hint, verified envelope revision)`. An envelope
/// that fails verification contributes nothing, so a corrupted or hostile row can
/// neither advance the counter to a value that bricks future saves nor pin it back.
///
/// This is monotonicity within one uncompromised store, not attacker-resistant
/// rollback: a same-UID writer that rewrites the hint along with the envelope
/// defeats it, as the module docs say.
///
/// A damaged hint or envelope is overwritten rather than treated as fatal, so the
/// owner always has a way to restore a usable map. The new revision is still one
/// past everything this store can verify, so repair never resets the counter to 1
/// while a genuine envelope is readable.
///
/// The hint is unauthenticated, so it is never allowed to be the reason a save
/// fails: when the hint leaves no room to advance, the revision comes from the
/// verified envelope alone. Otherwise one 8-byte write to the hint would end
/// minting for good, which is the opposite of a repair path.
///
/// # Errors
/// Returns the store failure, or a revision above [`MAX_REVISION`] when the
/// verified envelope is already there.
pub fn save(
    store: &mut Store<'_>,
    identity: &Identity,
    map: &CapabilityMap,
) -> Result<(), CapabilityIntegrityEvent> {
    let floor = stored_min_revision(store).unwrap_or(0);
    let verified = decode(store, identity)
        .ok()
        .flatten()
        .map_or(0, |(revision, _)| revision);
    let revision = floor
        .max(verified)
        .checked_add(1)
        .filter(|revision| *revision <= MAX_REVISION)
        .or_else(|| verified.checked_add(1))
        .filter(|revision| *revision <= MAX_REVISION)
        .ok_or(CapabilityIntegrityEvent::MalformedEnvelope)?;
    let device_id = identity.device_id().to_string();
    let preimage =
        SignedCapabilities::preimage(CAPABILITY_VERSION, revision, &device_id, &map.entries)?;
    let envelope = SignedCapabilities {
        version: CAPABILITY_VERSION,
        revision,
        device_id,
        entries: map.entries.clone(),
        sig: identity.sign(&preimage).to_string(),
    };
    let bytes =
        serde_json::to_vec(&envelope).map_err(|_| CapabilityIntegrityEvent::MalformedEnvelope)?;
    store
        .set_meta(CAPABILITY_KEY, &bytes)
        .map_err(|error: StoreError| CapabilityIntegrityEvent::Store(error.to_string()))?;
    store
        .set_meta(MIN_REVISION_KEY, &revision.to_be_bytes())
        .map_err(|error: StoreError| CapabilityIntegrityEvent::Store(error.to_string()))
}
