//! Account-attested direct (P2P) peer records.
//!
//! The account service signs a short-lived statement that an enrolled machine's identity key is
//! `publicKey` and that it belongs to `ownerKey`. Two machines of the same owner use it to pin
//! each other for the direct path without the manual `ferryx direct-trust` exchange.
//!
//! ```text
//! signing input = b"ferryx-account-direct-peer-v1" || 0x00 || payload
//! payload       = compact UTF-8 JSON, keys in exactly this order:
//!                 {"v":1,"machineId":"..","publicKey":"<base64 ed25519>","ownerKey":"..",
//!                  "enrollmentEpoch":<n>,"expiresAt":<unix seconds>}
//! envelope      = base64(payload) || "." || base64(signature over the signing input)
//! ```
//!
//! The domain separator differs from leases (`ferryx-account-lease-v1`) and grant submissions,
//! so no other account signature can be replayed as a peer record. `enrollmentEpoch` is the
//! account store's per-machine `enrollment_epoch`; a trust store only accepts a key change for a
//! strictly newer epoch.
//!
//! Trust-root caveat: in production the account service runs inside `ferryx-relay`, so the
//! account signing key is not independent of the relay host. Whoever controls the relay host's
//! account key can attest any key for any machine. Users who do not accept that keep manual pins
//! (which always win) or set `FERRYX_DIRECT_AUTO_TRUST=0`.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

pub const PEER_RECORD_VERSION: u32 = 1;
pub const PEER_RECORD_SIGNING_DOMAIN: &[u8] = b"ferryx-account-direct-peer-v1";
/// Short on purpose: a record only seeds a local pin, it is never a long-lived credential.
pub const PEER_RECORD_TTL_SECS: u64 = 86_400;

/// Field order is part of the signed payload; never reorder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerRecordClaims {
    pub v: u32,
    pub machine_id: String,
    pub public_key: String,
    pub owner_key: String,
    pub enrollment_epoch: u64,
    pub expires_at: u64,
}

fn signing_input(payload: &[u8]) -> Vec<u8> {
    let mut input = Vec::with_capacity(PEER_RECORD_SIGNING_DOMAIN.len() + 1 + payload.len());
    input.extend_from_slice(PEER_RECORD_SIGNING_DOMAIN);
    input.push(0);
    input.extend_from_slice(payload);
    input
}

pub fn sign_peer_record(
    key: &SigningKey,
    machine_id: &str,
    public_key: &str,
    owner_key: &str,
    enrollment_epoch: u64,
    expires_at: u64,
) -> Result<String, String> {
    let claims = PeerRecordClaims {
        v: PEER_RECORD_VERSION,
        machine_id: machine_id.to_string(),
        public_key: public_key.to_string(),
        owner_key: owner_key.to_string(),
        enrollment_epoch,
        expires_at,
    };
    let payload =
        serde_json::to_vec(&claims).map_err(|error| format!("peer record payload: {error}"))?;
    let signature = key.sign(&signing_input(&payload));
    Ok(format!(
        "{}.{}",
        STANDARD.encode(&payload),
        STANDARD.encode(signature.to_bytes())
    ))
}

/// Returns the claims only for a record this account key signed for `machine_id`, with a valid
/// Ed25519 `publicKey`, version 1, and `expiresAt > now_secs`.
pub fn verify_peer_record(
    account_public_key: &str,
    machine_id: &str,
    record: &str,
    now_secs: u64,
) -> Option<PeerRecordClaims> {
    let (payload_b64, signature_b64) = record.split_once('.')?;
    let payload = STANDARD.decode(payload_b64).ok()?;
    let signature = Signature::from_slice(&STANDARD.decode(signature_b64).ok()?).ok()?;
    let key_bytes: [u8; 32] = STANDARD
        .decode(account_public_key.trim())
        .ok()?
        .try_into()
        .ok()?;
    VerifyingKey::from_bytes(&key_bytes)
        .ok()?
        .verify(&signing_input(&payload), &signature)
        .ok()?;
    let claims: PeerRecordClaims = serde_json::from_slice(&payload).ok()?;
    if claims.v != PEER_RECORD_VERSION
        || claims.machine_id != machine_id
        || claims.expires_at <= now_secs
        || !crate::auth::is_valid_public_key(&claims.public_key)
    {
        return None;
    }
    Some(claims)
}

/// The nonce a machine signs (as `"{nonce}:{ts}"`, the same scheme as the lease request) to ask
/// for `target`'s record. Binding caller and target keeps a captured lease-request signature
/// from being replayed here, and one peer-record signature from being reused for another target.
pub fn peer_record_auth_nonce(caller_machine_id: &str, target_machine_id: &str) -> String {
    format!("ferryx-account-direct-peer-v1:{caller_machine_id}:{target_machine_id}")
}

pub const PEER_AUTH_MACHINE_HEADER: &str = "x-ferryx-machine-id";
pub const PEER_AUTH_TS_HEADER: &str = "x-ferryx-machine-ts";
pub const PEER_AUTH_SIG_HEADER: &str = "x-ferryx-machine-sig";

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn account() -> SigningKey {
        SigningKey::from_bytes(&[11; 32])
    }

    fn b64(key: &SigningKey) -> String {
        STANDARD.encode(key.verifying_key().to_bytes())
    }

    fn peer_key() -> String {
        b64(&SigningKey::from_bytes(&[12; 32]))
    }

    #[test]
    fn peer_record_round_trips() {
        let record =
            sign_peer_record(&account(), "m-1", &peer_key(), "org:t", 3, NOW + 60).unwrap();
        let claims = verify_peer_record(&b64(&account()), "m-1", &record, NOW).unwrap();
        assert_eq!(
            claims,
            PeerRecordClaims {
                v: 1,
                machine_id: "m-1".into(),
                public_key: peer_key(),
                owner_key: "org:t".into(),
                enrollment_epoch: 3,
                expires_at: NOW + 60,
            }
        );
    }

    #[test]
    fn peer_record_rejects_lease_and_grant_domain_signatures() {
        let key = account();
        // A lease is a different domain: its envelope never verifies as a peer record.
        let lease = crate::billing::lease::sign_lease(&key, "m-1", "u", NOW + 60).unwrap();
        assert!(verify_peer_record(&b64(&key), "m-1", &lease, NOW).is_none());

        // The same payload bytes signed under the lease or grant domain are rejected too.
        let claims = PeerRecordClaims {
            v: 1,
            machine_id: "m-1".into(),
            public_key: peer_key(),
            owner_key: "u".into(),
            enrollment_epoch: 1,
            expires_at: NOW + 60,
        };
        let payload = serde_json::to_vec(&claims).unwrap();
        for domain in [
            crate::billing::lease::LEASE_SIGNING_DOMAIN,
            crate::account_grants::GRANT_SUBMISSION_DOMAIN,
        ] {
            let mut input = domain.to_vec();
            input.push(0);
            input.extend_from_slice(&payload);
            let forged = format!(
                "{}.{}",
                STANDARD.encode(&payload),
                STANDARD.encode(key.sign(&input).to_bytes())
            );
            assert!(verify_peer_record(&b64(&key), "m-1", &forged, NOW).is_none());
        }
        // A peer record never verifies as a lease.
        let record = sign_peer_record(&key, "m-1", &peer_key(), "u", 1, NOW + 60).unwrap();
        assert!(crate::billing::lease::verify_lease(&b64(&key), "m-1", &record).is_none());
    }

    #[test]
    fn peer_record_rejects_other_machine_id() {
        let record = sign_peer_record(&account(), "m-1", &peer_key(), "u", 1, NOW + 60).unwrap();
        assert!(verify_peer_record(&b64(&account()), "m-2", &record, NOW).is_none());
    }

    #[test]
    fn peer_record_rejects_expired_and_foreign_signer() {
        let record = sign_peer_record(&account(), "m-1", &peer_key(), "u", 1, NOW).unwrap();
        assert!(verify_peer_record(&b64(&account()), "m-1", &record, NOW).is_none());
        assert!(verify_peer_record(&b64(&account()), "m-1", &record, NOW - 1).is_some());
        let other = SigningKey::from_bytes(&[13; 32]);
        assert!(verify_peer_record(&b64(&other), "m-1", &record, NOW - 1).is_none());
        let bad_key = sign_peer_record(&account(), "m-1", "not-a-key", "u", 1, NOW + 60).unwrap();
        assert!(verify_peer_record(&b64(&account()), "m-1", &bad_key, NOW).is_none());
    }
}
