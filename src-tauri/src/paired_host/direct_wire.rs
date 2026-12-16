//! Wire contract for `POST /api/v1/direct/offer` (machine bearer auth required).
//!
//! The relay is untrusted, so identity binding lives inside the signed session id:
//! - offer   `session_id = "fxd1|<source machine>|<target machine>|<uuid v4>"`,
//!   signed by the source machine's `identity.json` key (role Initiator);
//! - answer  `session_id = "<offer session_id>|<base64url sha256(offer transcript)>"`,
//!   signed by the target machine's key, so it binds the initiator cert + nonce.
//!
//! Machine ids never contain `|` (see `direct_trust::validate_machine_id`).
use super::direct::{
    candidate_is_routable, compute_offer_transcript, sort_candidates, DirectConnectionAnswer,
    DirectConnectionOffer, DirectRole, IdentityVerificationError, NatClass, MAX_DIRECT_CANDIDATES,
};
use super::direct_trust::validate_machine_id;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

pub const DIRECT_OFFER_PATH: [&str; 2] = ["direct", "offer"];
pub const MAX_DIRECT_BODY_BYTES: usize = 16 * 1024;
pub const MAX_DIRECT_CERT_BYTES: usize = 4 * 1024;
/// Signed `issued_at_ms` must be within this window of the verifier's clock.
pub const MAX_OFFER_SKEW_MS: u64 = 60_000;
const PREFIX: &str = "fxd1";

pub fn unix_now_ms() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    d.as_secs()
        .saturating_mul(1000)
        .saturating_add(u64::from(d.subsec_millis()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectOfferEnvelope {
    pub version: u32,
    pub source_machine_id: String,
    pub target_machine_id: String,
    pub offer: DirectConnectionOffer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectAnswerEnvelope {
    pub version: u32,
    pub answer: DirectConnectionAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("malformed direct envelope")]
    Malformed,
    #[error("direct envelope is addressed to another machine")]
    WrongTarget,
    #[error("direct offer timestamp is outside the accepted window")]
    Expired,
    #[error("direct peer signature is not from the trusted machine key")]
    BadSignature,
}

pub fn offer_session_id(source: &str, target: &str) -> String {
    format!("{PREFIX}|{source}|{target}|{}", uuid::Uuid::new_v4())
}

pub fn offer_digest(offer: &DirectConnectionOffer) -> String {
    let transcript = compute_offer_transcript(
        &offer.session_id,
        offer.public_endpoint,
        &offer.cert_der,
        &offer.punch_nonce,
        offer.role,
        offer.issued_at_ms,
    );
    base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        Sha256::digest(transcript),
    )
}

pub fn endpoint_is_routable(endpoint: std::net::SocketAddrV4) -> bool {
    let ip = endpoint.ip();
    endpoint.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
}

pub fn answer_session_id(offer: &DirectConnectionOffer) -> String {
    format!("{}|{}", offer.session_id, offer_digest(offer))
}

/// Structural checks the host runs BEFORE trust lookup or any UDP work.
/// Returns the source machine id whose trusted key must verify the offer.
pub fn check_offer(
    envelope: &DirectOfferEnvelope,
    own_machine_id: &str,
) -> Result<String, WireError> {
    check_offer_at(envelope, own_machine_id, unix_now_ms())
}

pub fn check_offer_at(
    envelope: &DirectOfferEnvelope,
    own_machine_id: &str,
    now_ms: u64,
) -> Result<String, WireError> {
    let offer = &envelope.offer;
    if offer.issued_at_ms.abs_diff(now_ms) > MAX_OFFER_SKEW_MS {
        return Err(WireError::Expired);
    }
    if envelope.version != 1
        || offer.role != DirectRole::Initiator
        || offer.cert_der.is_empty()
        || offer.cert_der.len() > MAX_DIRECT_CERT_BYTES
        || !endpoint_is_routable(offer.public_endpoint)
        || validate_machine_id(&envelope.source_machine_id).is_err()
    {
        return Err(WireError::Malformed);
    }
    check_session_binding(
        &offer.session_id,
        &envelope.source_machine_id,
        &envelope.target_machine_id,
        own_machine_id,
    )
}

/// The signed session id names the envelope's source and this machine as its target.
fn check_session_binding(
    session_id: &str,
    source_machine_id: &str,
    target_machine_id: &str,
    own_machine_id: &str,
) -> Result<String, WireError> {
    let parts: Vec<&str> = session_id.split('|').collect();
    let [PREFIX, source, target, nonce] = parts.as_slice() else {
        return Err(WireError::Malformed);
    };
    if *source != source_machine_id
        || uuid::Uuid::parse_str(nonce).map_or(true, |u| u.get_version_num() != 4)
    {
        return Err(WireError::Malformed);
    }
    if *target != target_machine_id || *target != own_machine_id {
        return Err(WireError::WrongTarget);
    }
    Ok(source_machine_id.to_owned())
}

/// Client-side verification of the host answer against the pending offer.
pub fn check_answer(
    pending: &DirectConnectionOffer,
    envelope: &DirectAnswerEnvelope,
    trusted_host_key: &ed25519_dalek::VerifyingKey,
) -> Result<(), WireError> {
    let answer = &envelope.answer;
    if envelope.version != 1
        || answer.cert_der.is_empty()
        || answer.cert_der.len() > MAX_DIRECT_CERT_BYTES
        || !endpoint_is_routable(answer.public_endpoint)
        || answer.session_id != answer_session_id(pending)
    {
        return Err(WireError::Malformed);
    }
    answer
        .verify(trusted_host_key)
        .map_err(|_| WireError::BadSignature)
}

/// Host capability (a `true` field of `/api/v1/capabilities`) that admits a v2 offer.
pub const DIRECT_OFFER_V2_CAPABILITY: &str = "directOfferV2";
/// Host capability field carrying the host's own [`NatClass`] (D1.14); absent reads as unknown.
pub const DIRECT_NAT_CLASS_CAPABILITY: &str = "directNatClass";
/// Kill switch for v2 on both sides, read at use time: `0` sends and accepts v1 only.
pub const DIRECT_OFFER_V2_ENV: &str = "FERRYX_DIRECT_OFFER_V2";

pub fn offer_v2_enabled() -> bool {
    std::env::var(DIRECT_OFFER_V2_ENV)
        .map(|value| value.trim() != "0")
        .unwrap_or(true)
}

/// v2 offer (D1.2): every candidate address of the initiator instead of one IPv4 endpoint, and
/// its NAT class, all inside the signature. A separate struct, so v1's `deny_unknown_fields`
/// never sees a v2 field and v1 bytes stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectOfferEnvelopeV2 {
    pub version: u32,
    pub source_machine_id: String,
    pub target_machine_id: String,
    pub offer: DirectOfferV2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectOfferV2 {
    pub session_id: String,
    pub candidates: Vec<SocketAddr>,
    pub cert_der: Vec<u8>,
    #[serde(with = "super::direct::offer::base64_bytes_32")]
    pub punch_nonce: [u8; 32],
    pub role: DirectRole,
    pub issued_at_ms: u64,
    pub nat_class: NatClass,
    #[serde(with = "super::direct::offer::base64_bytes_64")]
    pub signature: [u8; 64],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectAnswerEnvelopeV2 {
    pub version: u32,
    pub answer: DirectAnswerV2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DirectAnswerV2 {
    pub session_id: String,
    pub candidates: Vec<SocketAddr>,
    pub cert_der: Vec<u8>,
    #[serde(with = "super::direct::offer::base64_bytes_32")]
    pub punch_nonce: [u8; 32],
    pub role: DirectRole,
    pub issued_at_ms: u64,
    pub nat_class: NatClass,
    #[serde(with = "super::direct::offer::base64_bytes_64")]
    pub signature: [u8; 64],
}

/// The signed fields shared by the v2 offer and answer.
pub struct V2Fields<'a> {
    pub session_id: &'a str,
    pub candidates: &'a [SocketAddr],
    pub cert_der: &'a [u8],
    pub punch_nonce: &'a [u8; 32],
    pub role: DirectRole,
    pub issued_at_ms: u64,
    pub nat_class: NatClass,
}

fn push_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(bytes);
}

/// v2 transcript: `domain`, then u32-BE length-prefixed session id, the candidate list (its
/// count, then each candidate in wire order as `ip:port` UTF-8), cert DER and punch nonce, a
/// role byte, `issued_at_ms` u64 BE and the length-prefixed NAT class. Sorting here makes the
/// signature independent of the order the candidates travel in.
fn compute_v2_transcript(domain: &[u8], fields: &V2Fields<'_>) -> Vec<u8> {
    let mut candidates = fields.candidates.to_vec();
    sort_candidates(&mut candidates);
    let mut buf = Vec::with_capacity(256 + fields.cert_der.len());
    buf.extend_from_slice(domain);
    push_prefixed(&mut buf, fields.session_id.as_bytes());
    buf.extend_from_slice(
        &u32::try_from(candidates.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for candidate in &candidates {
        push_prefixed(&mut buf, candidate.to_string().as_bytes());
    }
    push_prefixed(&mut buf, fields.cert_der);
    push_prefixed(&mut buf, fields.punch_nonce);
    buf.push(match fields.role {
        DirectRole::Initiator => 1,
        DirectRole::Responder => 2,
    });
    buf.extend_from_slice(&fields.issued_at_ms.to_be_bytes());
    push_prefixed(&mut buf, fields.nat_class.as_str().as_bytes());
    buf
}

pub fn compute_offer_transcript_v2(fields: &V2Fields<'_>) -> Vec<u8> {
    compute_v2_transcript(b"ferryx-direct-offer-v2\0", fields)
}

pub fn compute_answer_transcript_v2(fields: &V2Fields<'_>) -> Vec<u8> {
    compute_v2_transcript(b"ferryx-direct-answer-v2\0", fields)
}

fn verify_transcript(
    transcript: &[u8],
    signature: &[u8; 64],
    key: &ed25519_dalek::VerifyingKey,
) -> Result<(), IdentityVerificationError> {
    key.verify_strict(transcript, &ed25519_dalek::Signature::from_bytes(signature))
        .map_err(|_| IdentityVerificationError::InvalidSignature)
}

impl DirectOfferV2 {
    pub fn signed_fields(&self) -> V2Fields<'_> {
        V2Fields {
            session_id: &self.session_id,
            candidates: &self.candidates,
            cert_der: &self.cert_der,
            punch_nonce: &self.punch_nonce,
            role: self.role,
            issued_at_ms: self.issued_at_ms,
            nat_class: self.nat_class,
        }
    }

    pub fn new_at(
        session_id: String,
        candidates: Vec<SocketAddr>,
        cert_der: Vec<u8>,
        punch_nonce: [u8; 32],
        issued_at_ms: u64,
        nat_class: NatClass,
        signing_key: &ed25519_dalek::SigningKey,
    ) -> Self {
        use ed25519_dalek::Signer;
        let mut offer = Self {
            session_id,
            candidates,
            cert_der,
            punch_nonce,
            role: DirectRole::Initiator,
            issued_at_ms,
            nat_class,
            signature: [0; 64],
        };
        offer.signature = signing_key
            .sign(&compute_offer_transcript_v2(&offer.signed_fields()))
            .to_bytes();
        offer
    }

    pub fn verify(
        &self,
        trusted_key: &ed25519_dalek::VerifyingKey,
    ) -> Result<(), IdentityVerificationError> {
        verify_transcript(
            &compute_offer_transcript_v2(&self.signed_fields()),
            &self.signature,
            trusted_key,
        )
    }

    /// `"<offer session_id>|<base64url sha256(offer v2 transcript)>"`, as in v1.
    pub fn answer_session_id(&self) -> String {
        let digest = Sha256::digest(compute_offer_transcript_v2(&self.signed_fields()));
        format!(
            "{}|{}",
            self.session_id,
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, digest)
        )
    }
}

impl DirectAnswerV2 {
    pub fn signed_fields(&self) -> V2Fields<'_> {
        V2Fields {
            session_id: &self.session_id,
            candidates: &self.candidates,
            cert_der: &self.cert_der,
            punch_nonce: &self.punch_nonce,
            role: self.role,
            issued_at_ms: self.issued_at_ms,
            nat_class: self.nat_class,
        }
    }

    pub fn new_at(
        offer: &DirectOfferV2,
        candidates: Vec<SocketAddr>,
        cert_der: Vec<u8>,
        punch_nonce: [u8; 32],
        issued_at_ms: u64,
        nat_class: NatClass,
        signing_key: &ed25519_dalek::SigningKey,
    ) -> Self {
        use ed25519_dalek::Signer;
        let mut answer = Self {
            session_id: offer.answer_session_id(),
            candidates,
            cert_der,
            punch_nonce,
            role: DirectRole::Responder,
            issued_at_ms,
            nat_class,
            signature: [0; 64],
        };
        answer.signature = signing_key
            .sign(&compute_answer_transcript_v2(&answer.signed_fields()))
            .to_bytes();
        answer
    }

    pub fn verify(
        &self,
        trusted_key: &ed25519_dalek::VerifyingKey,
    ) -> Result<(), IdentityVerificationError> {
        verify_transcript(
            &compute_answer_transcript_v2(&self.signed_fields()),
            &self.signature,
            trusted_key,
        )
    }
}

/// 1..=[`MAX_DIRECT_CANDIDATES`] distinct, routable candidates.
fn candidates_are_valid(candidates: &[SocketAddr]) -> bool {
    let mut sorted = candidates.to_vec();
    sort_candidates(&mut sorted);
    !candidates.is_empty()
        && candidates.len() <= MAX_DIRECT_CANDIDATES
        && sorted.len() == candidates.len()
        && candidates.iter().all(candidate_is_routable)
}

/// v2 counterpart of [`check_offer_at`]: the same window, role, cert and session-binding rules,
/// with the candidate list in place of the single endpoint.
pub fn check_offer_v2_at(
    envelope: &DirectOfferEnvelopeV2,
    own_machine_id: &str,
    now_ms: u64,
) -> Result<String, WireError> {
    let offer = &envelope.offer;
    if offer.issued_at_ms.abs_diff(now_ms) > MAX_OFFER_SKEW_MS {
        return Err(WireError::Expired);
    }
    if envelope.version != 2
        || offer.role != DirectRole::Initiator
        || offer.cert_der.is_empty()
        || offer.cert_der.len() > MAX_DIRECT_CERT_BYTES
        || !candidates_are_valid(&offer.candidates)
        || validate_machine_id(&envelope.source_machine_id).is_err()
    {
        return Err(WireError::Malformed);
    }
    check_session_binding(
        &offer.session_id,
        &envelope.source_machine_id,
        &envelope.target_machine_id,
        own_machine_id,
    )
}

/// v2 counterpart of [`check_answer`].
pub fn check_answer_v2(
    pending: &DirectOfferV2,
    envelope: &DirectAnswerEnvelopeV2,
    trusted_host_key: &ed25519_dalek::VerifyingKey,
) -> Result<(), WireError> {
    let answer = &envelope.answer;
    if envelope.version != 2
        || answer.role != DirectRole::Responder
        || answer.cert_der.is_empty()
        || answer.cert_der.len() > MAX_DIRECT_CERT_BYTES
        || !candidates_are_valid(&answer.candidates)
        || answer.session_id != pending.answer_session_id()
    {
        return Err(WireError::Malformed);
    }
    answer
        .verify(trusted_host_key)
        .map_err(|_| WireError::BadSignature)
}

#[cfg(test)]
#[path = "direct_wire_tests.rs"]
mod tests;
