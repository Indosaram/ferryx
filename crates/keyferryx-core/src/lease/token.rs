//! Token issuance and verification for signed lease metadata.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signature, Verifier};

use crate::identity::Identity;

use super::{
    state::check_time, validate_http, Lease, LeaseError, LeaseStateStore, Purpose, MAX_TTL,
};

/// Encodes a token as `base64url(postcard(lease)).base64url(signature)`.
///
/// Validates the whole lease before signing, then registers the lease id so a
/// later state-file reset cannot turn a valid token into an orphan.
///
/// # Errors
/// Returns a validation error, [`LeaseError::MalformedToken`] or a persistence error.
pub fn issue(
    identity: &Identity,
    lease: &Lease,
    state: &mut LeaseStateStore<'_>,
) -> Result<String, LeaseError> {
    validate(lease)?;
    let payload = postcard::to_allocvec(lease).map_err(|_| LeaseError::MalformedToken)?;
    let encoded = URL_SAFE_NO_PAD.encode(payload);
    let signature = URL_SAFE_NO_PAD.encode(identity.sign(encoded.as_bytes()).to_bytes());
    state.register(lease.lease_id)?;
    Ok(format!("{encoded}.{signature}"))
}

/// Validates every field that a hand-constructed `Lease` could forge.
fn validate(lease: &Lease) -> Result<(), LeaseError> {
    let ttl = lease.expires_at.saturating_sub(lease.issued_at);
    Lease::validate_ttl(ttl)?;
    if lease.expires_at <= lease.issued_at || ttl > MAX_TTL {
        return Err(LeaseError::InvalidTtl(ttl));
    }
    if lease.max_uses == 0 {
        return Err(LeaseError::InvalidMaxUses);
    }
    match &lease.purpose {
        Purpose::Exec {
            program_path,
            argv_template,
            env_name,
            interpreter_approved,
            ..
        } => {
            let canonical =
                std::fs::canonicalize(program_path).map_err(|_| LeaseError::NonCanonicalPath)?;
            if canonical != *program_path || !canonical.is_absolute() {
                return Err(LeaseError::NonCanonicalPath);
            }
            if super::is_interpreter(&canonical) && !interpreter_approved {
                return Err(LeaseError::InterpreterNotApproved);
            }
            for slot in argv_template {
                if let super::ArgSlot::Param { name, pattern } = slot {
                    if name.is_empty() || name.len() > super::MAX_PARAM_BYTES {
                        return Err(LeaseError::InvalidParamName(name.clone()));
                    }
                    let anchored = format!("^(?:{pattern})$");
                    regex::Regex::new(&anchored)
                        .map_err(|_| LeaseError::InvalidPattern(pattern.clone()))?;
                }
            }
            if env_name.is_empty()
                || !env_name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(LeaseError::InvalidEnvName(env_name.clone()));
            }
        }
        Purpose::Http {
            host_allow,
            header_name,
            scheme_prefix,
        } => validate_http(host_allow, header_name, scheme_prefix.as_deref())?,
        Purpose::BrowserFill { origin } => {
            if origin.is_empty()
                || !origin.contains("://")
                || origin.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
            {
                return Err(LeaseError::NonCanonicalPath);
            }
        }
        Purpose::SshAskpass { host } => {
            if host.is_empty() || host.bytes().any(|byte| byte <= 0x20 || byte == 0x7f) {
                return Err(LeaseError::EmptyHostAllowlist);
            }
        }
    }
    Ok(())
}

/// Verifies a token, applies all scope checks and consumes one use atomically.
///
/// # Errors
/// Returns the first failing scope check: signature, time, machine, principal,
/// revocation, then uses.
pub fn verify(
    token: &str,
    now: i64,
    expected_machine: &str,
    expected_principal: &str,
    store: &mut LeaseStateStore<'_>,
) -> Result<(), LeaseError> {
    let lease = verify_readonly(token, now, expected_machine, expected_principal, store)?;
    store.consume(&lease, now)
}

/// Checks every lease invariant without consuming a use.
///
/// This lets a caller refuse invalid, expired, revoked or overused tokens before
/// touching any filesystem state that could leak a different failure reason.
///
/// # Errors
/// Returns the first failing scope check: signature, time, machine, principal,
/// registration, revocation or uses.
pub fn verify_readonly(
    token: &str,
    now: i64,
    expected_machine: &str,
    expected_principal: &str,
    store: &LeaseStateStore<'_>,
) -> Result<Lease, LeaseError> {
    let lease = decode_verified(token, store)?;
    check_time(&lease, now)?;
    if lease.machine_id != expected_machine {
        return Err(LeaseError::MachineMismatch);
    }
    if lease.principal != expected_principal {
        return Err(LeaseError::PrincipalMismatch);
    }
    if !store.is_registered(&lease.lease_id) || store.is_blocked(&lease) {
        return Err(LeaseError::Revoked);
    }
    if store.uses(&lease.lease_id) >= lease.max_uses {
        return Err(LeaseError::MaxUsesExceeded);
    }
    Ok(lease)
}

/// Verifies the token signature and decodes its metadata without consuming a use.
///
/// Callers must still run [`verify`] to enforce time, principal, machine,
/// revocation and use limits. This exists only to inspect the pinned purpose
/// before deciding whether execution is allowed at all.
///
/// # Errors
/// Returns a signature, encoding or decoding failure.
pub fn decode_verified(token: &str, store: &LeaseStateStore<'_>) -> Result<Lease, LeaseError> {
    let (payload, signature) = token.split_once('.').ok_or(LeaseError::MalformedToken)?;
    let signature_bytes = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| LeaseError::MalformedToken)?;
    let signature =
        Signature::from_slice(&signature_bytes).map_err(|_| LeaseError::MalformedToken)?;
    store
        .verifying_key()
        .verify(payload.as_bytes(), &signature)
        .map_err(|_| LeaseError::BadSignature)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| LeaseError::MalformedToken)?;
    postcard::from_bytes(&bytes).map_err(|_| LeaseError::MalformedToken)
}
