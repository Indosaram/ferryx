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
pub mod autofill;
pub use ferryx_browser::browser::vault::crypto;
pub use ferryx_browser::browser::vault::generator;
pub mod grants;
pub mod keystore;
pub(crate) mod legacy;
pub(crate) mod legacy_io;
pub mod migrate;
pub use ferryx_browser::browser::vault::origin;
pub mod owner_client;
pub mod provider;
pub mod reauth;
pub mod store;
pub(crate) mod unified;

#[cfg(test)]
mod migrate_tests;
#[cfg(test)]
pub(crate) mod test_broker;

pub use agent_fill::{
    browser_fill_login, AgentFillContext, AgentFillError, LeaseVerification, VerifiedLease,
};
pub use autofill::{
    fill_for_page, fill_script, is_capture_envelope, parse_submission, PendingPrompts,
    SubmittedLogin, VaultSavePrompt, BROWSER_VAULT_SAVE_PROMPT_EVENT,
};
pub use migrate::{open_or_migrate, MigrationOutcome, MigrationStatus, MIGRATION_FAILED};
pub use origin::{credential_origin_matches, origin_of_page, CredentialOrigin};
pub use store::{NewLogin, VaultError, VaultItemSummary, VaultStore};

/// The vault's directory under the app data dir.
pub const VAULT_DIR: &str = "browser-vault";
