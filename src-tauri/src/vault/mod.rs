//! Ferryx-hosted keyferryx broker.
//!
//! The daemon owns the broker's single-writer lock for its whole lifetime. Owner operations are
//! reachable only through the daemon's `VaultOwnerV1` request, and the broker's agent surface is
//! published in the daemon runtime directory as `vault-agent.sock` (`vault-agent.port` plus
//! `vault-agent.token` where there are no unix sockets).

pub mod account_mailbox;
#[cfg(test)]
mod account_mailbox_tests;
pub mod auto_sync;
pub mod broker_host;
#[cfg(feature = "desktop")]
pub mod browser_fill_handler;
pub mod browser_fill_proxy;
pub mod cli;
// Test builds and QA builds only. `cfg(test)` keeps the unit tests runnable without turning the
// feature on; a non-test build without the feature does not compile this module at all, so a
// release binary has no scripted-presence code path.
#[cfg(test)]
mod device_sync_ipc_tests;
pub mod owner_ipc;
pub mod policy_sync;
#[cfg(any(test, feature = "vault-scripted-presence"))]
pub mod qa_presence;
pub mod remote_approval;
#[cfg(test)]
mod remote_approval_tests;
pub mod remote_lease;
pub mod remote_service;
#[cfg(test)]
mod remote_service_tests;

pub use ferryx_vault::{
    browser_sync_keys, cloud_run_secret, cloud_secrets, device_sync, joiner, joiner_cli,
    mcp_register, store_lock,
};

pub use broker_host::{
    session_socket, vault_home, VaultBrokerError, VaultBrokerErrorCode, VaultBrokerHost,
    VaultBrokerSlot, VaultBrokerStatus, BROKER_ACQUIRE_TIMEOUT, PENDING_REVOCATIONS_FILE,
    VAULT_AGENT_PORT_FILE, VAULT_AGENT_SOCKET_FILE, VAULT_AGENT_TOKEN_FILE,
    VAULT_BROKER_CAPABILITY,
};
#[cfg(feature = "desktop")]
pub use browser_fill_handler::FerryxBrowserFillHandler;
pub use browser_fill_proxy::GuiBrowserFillProxy;
pub use device_sync::{VAULT_CAUSAL_CAPABILITY, VAULT_SYNC_CAPABILITY};
pub use joiner::{HostJoinReply, JoinError, JoinOutcome};
pub use policy_sync::VaultPolicySyncHook;
pub use remote_approval::{
    RemoteApprovalDecisionEnvelope, RemoteApprovalOffer, RemoteApprovalService,
    REMOTE_APPROVAL_CAPABILITY,
};
pub use remote_lease::VAULT_REMOTE_LEASE_CAPABILITY;

/// The presence boundary a broker generation must use.
///
/// Production builds get the OS boundary and cannot ask for anything else: the scripted branch is
/// compiled only under `vault-scripted-presence` (alias `qa-scripted-presence`) or test builds,
/// so a default/release binary has no way to reach a scripted approval.
#[must_use]
pub fn broker_presence() -> std::sync::Arc<dyn keyferryx_core::presence::Presence> {
    #[cfg(any(test, feature = "vault-scripted-presence"))]
    {
        match qa_presence::presence_from_env() {
            Ok(presence) => presence,
            // A QA build configured with a broken script must deny visibly rather than fall back to
            // the OS prompt: an operator would then approve a run whose script never took effect.
            Err(error) => {
                tracing::error!(%error, "QA presence script is unusable; refusing every decision");
                std::sync::Arc::new(qa_presence::RefusedPresence::new(error.to_string()))
            }
        }
    }
    #[cfg(not(any(test, feature = "vault-scripted-presence")))]
    {
        std::sync::Arc::new(keyferryx_core::presence::OsPresence)
    }
}

/// Escapes the one separator the principal encoding uses, so a workspace id or pane id that
/// contains `:` or `%` cannot forge a different identity.
fn escape_principal_segment(segment: &str) -> String {
    if !segment.contains([':', '%']) {
        return segment.to_owned();
    }
    let mut escaped = String::with_capacity(segment.len() + 8);
    for character in segment.chars() {
        match character {
            '%' => escaped.push_str("%25"),
            ':' => escaped.push_str("%3A"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Principal bound to one Ferryx pane.
///
/// The encoding is injective: distinct `(workspace, session)` pairs never share a principal, so
/// revoking one pane's capability can never retire another's. A missing or blank workspace id is
/// the empty leading segment (`ferryx:<session>` has an empty one), which no real workspace id can
/// produce because those are non-blank, and both segments escape `:` and `%`.
#[must_use]
pub fn session_principal(workspace_id: Option<&str>, session_id: &str) -> String {
    let workspace = workspace_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(escape_principal_segment)
        .unwrap_or_default();
    format!(
        "ferryx:{workspace}:{}",
        escape_principal_segment(session_id.trim())
    )
}

/// Whether this process should start the broker at daemon startup.
///
/// The broker's writer lock is per vault home, not per runtime directory, so a test that starts a
/// daemon without isolating `FERRYX_VAULT_HOME` would take the developer's real vault. Tests
/// therefore opt in explicitly; production always starts it.
#[must_use]
pub fn broker_starts_in_this_process() -> bool {
    let disabled =
        std::env::var_os("FERRYX_DISABLE_VAULT_BROKER").is_some_and(|value| value != "0");
    // Tests start the broker only with an isolated vault home; production always may.
    let allowed_here = !cfg!(test) || std::env::var_os("FERRYX_VAULT_HOME").is_some();
    !disabled && allowed_here
}

#[cfg(test)]
mod principal_tests {
    use super::session_principal;

    #[test]
    fn principal_keeps_the_documented_shape_for_real_ids() {
        assert_eq!(
            session_principal(Some("ws-1"), "session-1"),
            "ferryx:ws-1:session-1"
        );
    }

    #[test]
    fn distinct_panes_never_share_a_principal() {
        // The separator is not free to collide: `a:b`+`c` used to encode exactly like `a`+`b:c`,
        // so closing one pane revoked the other's capability.
        assert_ne!(
            session_principal(Some("a:b"), "c"),
            session_principal(Some("a"), "b:c")
        );
        // An absent workspace is an empty segment, not the literal name `default`, so an
        // unmanaged pane can never collide with a workspace actually called `default`.
        assert_ne!(
            session_principal(None, "s"),
            session_principal(Some("default"), "s")
        );
        assert_eq!(session_principal(None, "s"), "ferryx::s");
        assert_eq!(session_principal(Some("   "), "s"), "ferryx::s");
        // The escape itself is escaped, so an encoded separator cannot be forged either.
        assert_ne!(
            session_principal(Some("w%3A"), "s"),
            session_principal(Some("w"), "s")
        );
        assert_eq!(session_principal(Some("w%3A"), "s"), "ferryx:w%253A:s");
    }
}
