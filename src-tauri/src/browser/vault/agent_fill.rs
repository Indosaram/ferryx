//! Terminal-agent bridge for filling a browser login from a verified keyferryx lease.
//!
//! Routes a verified `Purpose::BrowserFill { origin }` lease directly into
//! `autofill::fill_for_page` (reusing the single isolated-world `fill.js` script) while enforcing
//! exact origin matching and preserving the F6 `AuthorityState::eval_blocks_vault` exclusion.

use keyferryx_core::lease::{Lease, LeaseError, LeaseStateStore, Purpose};
use zeroize::Zeroizing;

use crate::browser::agent::authority::AuthorityState;
use crate::browser::agent::protocol::ControllerId;

use super::autofill::fill_for_page;
use super::origin::{canonicalize_origin, credential_origin_matches, origin_of_page};
use super::store::{VaultError, VaultStore};

/// Failure modes for terminal-agent `browser_fill_login`. Never carries secret values.
#[derive(Debug, thiserror::Error)]
pub enum AgentFillError {
    #[error("lease purpose is not browser fill")]
    WrongPurpose,
    #[error("page origin does not match lease or credential origin (expected {expected}, got {actual})")]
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
    /// Verifies `verification.token` against `lease_state` and binds the verified `lease`.
    pub fn verify(
        lease: Lease,
        verification: &LeaseVerification<'_>,
        lease_state: &mut LeaseStateStore<'_>,
    ) -> Result<Self, AgentFillError> {
        if lease.machine_id != verification.expected_machine {
            return Err(AgentFillError::Lease(LeaseError::MachineMismatch));
        }
        if lease.principal != verification.expected_principal {
            return Err(AgentFillError::Lease(LeaseError::PrincipalMismatch));
        }
        keyferryx_core::lease::verify(
            verification.token,
            verification.now,
            verification.expected_machine,
            verification.expected_principal,
            lease_state,
        )?;
        Ok(Self { lease })
    }

    /// Wraps a `Lease` already verified by the broker boundary.
    pub const fn from_verified(lease: Lease) -> Self {
        Self { lease }
    }

    pub const fn lease(&self) -> &Lease {
        &self.lease
    }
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

    if ctx.authority.eval_blocks_vault(ctx.controller, ctx.page_url)
        || ctx.authority.eval_blocks_vault(ctx.controller, lease_origin_raw)
    {
        return Err(AgentFillError::EvalBlocksVault);
    }

    let lease_origin = canonicalize_origin(lease_origin_raw).map_err(|_| {
        AgentFillError::OriginMismatch {
            expected: lease_origin_raw.to_owned(),
            actual: ctx.page_url.to_owned(),
        }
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
