//! Terminal-agent bridge for filling a browser login from a verified keyferryx lease.
//!
//! Routes a verified `Purpose::BrowserFill { origin }` lease directly into
//! `autofill::fill_for_page` (reusing the single isolated-world `fill.js` script) while enforcing
//! exact origin matching and preserving the F6 `AuthorityState::eval_blocks_vault` exclusion.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use keyferryx_core::lease::{Lease, LeaseError, LeaseStateStore, Purpose};
use zeroize::Zeroizing;

use crate::browser::agent::authority::AuthorityState;
use crate::browser::agent::ControllerId;

use super::autofill::fill_for_page;
use super::origin::{canonicalize_origin, credential_origin_matches, origin_of_page};
use super::store::{VaultError, VaultStore};

/// Failure modes for terminal-agent `browser_fill_login`. Never carries secret values.
#[derive(Debug, thiserror::Error)]
pub enum AgentFillError {
    #[error("lease purpose is not browser fill")]
    WrongPurpose,
    #[error(
        "page origin does not match lease or credential origin (expected {expected}, got {actual})"
    )]
    OriginMismatch { expected: String, actual: String },
    #[error("this controller holds an eval grant on this origin, so a credential could be read back after filling; revoke the eval grant to use the vault")]
    EvalBlocksVault,
    #[error(transparent)]
    Lease(#[from] LeaseError),
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// Inputs required to verify a signed keyferryx lease token against the broker's lease state.
#[derive(Clone, Copy, Debug)]
pub struct LeaseVerification<'a> {
    pub token: &'a str,
    pub now: i64,
    pub expected_machine: &'a str,
    pub expected_principal: &'a str,
}

/// Type-state wrapper proving a lease passed `keyferryx_core::lease::verify` at the broker
/// boundary before reaching browser autofill.
#[derive(Clone, Debug)]
pub struct VerifiedLease {
    lease: Lease,
}

impl VerifiedLease {
    /// Verifies `verification.token` against `lease_state` and derives the bound `Lease` directly
    /// from the verified canonical token payload.
    ///
    /// No caller-supplied `Lease` is accepted, so callers cannot pair a valid token for one item
    /// or origin with forged metadata for another.
    ///
    /// Verification consumes one use. This bridge is the fill's admission point for the token it
    /// is handed, so a read-only check here would let one single-use token fill any number of
    /// times. A caller that already consumed the use for this fill must not call this again.
    pub fn verify(
        verification: &LeaseVerification<'_>,
        lease_state: &mut LeaseStateStore<'_>,
    ) -> Result<Self, AgentFillError> {
        keyferryx_core::lease::verify(
            verification.token,
            verification.now,
            verification.expected_machine,
            verification.expected_principal,
            lease_state,
        )?;
        let lease = decode_canonical_lease(verification.token)?;
        if lease.machine_id != verification.expected_machine {
            return Err(AgentFillError::Lease(LeaseError::MachineMismatch));
        }
        if lease.principal != verification.expected_principal {
            return Err(AgentFillError::Lease(LeaseError::PrincipalMismatch));
        }
        Ok(Self { lease })
    }

    pub const fn lease(&self) -> &Lease {
        &self.lease
    }
}

/// Decodes a verified `base64url(postcard(lease)).base64url(signature)` token payload and
/// enforces canonical encoding with no trailing bytes.
fn decode_canonical_lease(token: &str) -> Result<Lease, AgentFillError> {
    let (payload, signature) = token.split_once('.').ok_or(LeaseError::MalformedToken)?;
    if payload.is_empty() || signature.is_empty() || signature.contains('.') {
        return Err(AgentFillError::Lease(LeaseError::MalformedToken));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| LeaseError::MalformedToken)?;
    let (lease, trailing) =
        postcard::take_from_bytes::<Lease>(&bytes).map_err(|_| LeaseError::MalformedToken)?;
    if !trailing.is_empty() {
        return Err(AgentFillError::Lease(LeaseError::MalformedToken));
    }
    let canonical = postcard::to_allocvec(&lease).map_err(|_| LeaseError::MalformedToken)?;
    if canonical != bytes || URL_SAFE_NO_PAD.encode(&canonical) != payload {
        return Err(AgentFillError::Lease(LeaseError::MalformedToken));
    }
    Ok(lease)
}

/// Browser authority and target page context for `browser_fill_login`.
pub struct AgentFillContext<'a> {
    pub page_url: &'a str,
    pub authority: &'a AuthorityState,
    pub controller: &'a ControllerId,
}

/// Routes a verified `Purpose::BrowserFill { origin }` lease into `autofill::fill_for_page`.
///
/// Enforces:
/// 1. Lease purpose is `Purpose::BrowserFill { origin }`.
/// 2. `AuthorityState::eval_blocks_vault` is false for both `ctx.page_url` and the lease origin.
/// 3. Exact origin match between the lease origin, `ctx.page_url`, and the stored credential.
/// 4. Produces the fill script exclusively via `autofill::fill_for_page` (`fill.js`).
pub fn browser_fill_login(
    store: &VaultStore,
    verified: &VerifiedLease,
    ctx: &AgentFillContext<'_>,
) -> Result<Zeroizing<String>, AgentFillError> {
    let lease = verified.lease();
    let lease_origin_raw = match &lease.purpose {
        Purpose::BrowserFill { origin } => origin.as_str(),
        Purpose::Exec { .. } | Purpose::Http { .. } | Purpose::SshAskpass { .. } => {
            return Err(AgentFillError::WrongPurpose);
        }
        _ => return Err(AgentFillError::WrongPurpose),
    };

    if ctx
        .authority
        .eval_blocks_vault(ctx.controller, ctx.page_url)
        || ctx
            .authority
            .eval_blocks_vault(ctx.controller, lease_origin_raw)
    {
        return Err(AgentFillError::EvalBlocksVault);
    }

    let lease_origin =
        canonicalize_origin(lease_origin_raw).map_err(|_| AgentFillError::OriginMismatch {
            expected: lease_origin_raw.to_owned(),
            actual: ctx.page_url.to_owned(),
        })?;
    let page_origin = origin_of_page(ctx.page_url).map_err(|_| AgentFillError::OriginMismatch {
        expected: lease_origin.as_str().to_owned(),
        actual: ctx.page_url.to_owned(),
    })?;

    if lease_origin != page_origin
        || !credential_origin_matches(lease_origin.as_str(), ctx.page_url)
    {
        return Err(AgentFillError::OriginMismatch {
            expected: lease_origin.as_str().to_owned(),
            actual: page_origin.as_str().to_owned(),
        });
    }

    let credential = store.credential(&lease.item_id.to_string())?;
    if credential.origin != lease_origin
        || !credential_origin_matches(credential.origin.as_str(), ctx.page_url)
    {
        return Err(AgentFillError::OriginMismatch {
            expected: credential.origin.as_str().to_owned(),
            actual: page_origin.as_str().to_owned(),
        });
    }

    fill_for_page(&credential, ctx.page_url).map_err(AgentFillError::from)
}
