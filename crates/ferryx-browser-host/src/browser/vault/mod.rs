//! Browser password vault: an encrypted login store whose key lives in the OS keystore, login
//! capture and save prompts, exact-origin autofill, and a password generator.
//!
//! Provenance: ported from Maho (Project-Maho/maho-browser@c2830251,
//! maho/crates/maho-core vault_crypto, vault_manager/origin.rs, vault_generator and
//! maho/crates/maho-types vault types) under the owner's grant to reuse Maho code.
//!
//! Confidentiality boundary: the agent-facing surface never returns a stored secret. It writes
//! the secret into a page field the user already approved for that exact origin and reports only
//! a closed status token. This guarantee covers agents that do NOT hold an eval grant on that
//! origin: an eval-capable controller runs script in the page world, where a filled value is
//! readable, so the vault refuses such a controller outright (see
//! `AuthorityState::eval_blocks_vault`) instead of claiming general non-exfiltration.

pub mod agent_fill;
pub use ferryx_browser::browser::vault::{
    autofill, crypto, generator, grants, keystore, origin, passkey, reauth, store, totp,
};
pub mod migrate;
pub mod owner_client;
pub mod provider;

#[cfg(test)]
mod migrate_tests;
#[cfg(any(test, feature = "test-support"))]
pub use ferryx_browser::browser::vault::test_broker;

pub use agent_fill::{
    browser_fill_login, AgentFillContext, AgentFillError, LeaseVerification, VerifiedLease,
};
pub use autofill::{
    fill_for_page, fill_script, fill_totp_for_page, fill_totp_script, is_capture_envelope,
    parse_submission, PendingPrompts, SubmittedLogin, VaultSavePrompt,
    BROWSER_VAULT_SAVE_PROMPT_EVENT,
};
pub use migrate::{open_or_migrate, MigrationOutcome, MigrationStatus, MIGRATION_FAILED};
pub use origin::{credential_origin_matches, origin_of_page, CredentialOrigin};
pub use passkey::{
    PasskeyAlgorithm, PasskeyAssertion, PasskeyError, PasskeyRecord, PasskeyStore, PasskeySummary,
};
pub use store::{NewLogin, VaultError, VaultItemSummary, VaultStore};
pub use totp::{TotpAlgorithm, TotpError, TotpStore, TotpSummary, TotpUri};

pub use ferryx_browser::browser::vault::VAULT_DIR;
