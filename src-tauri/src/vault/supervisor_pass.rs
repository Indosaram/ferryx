//! Issues vault passes to the agents this daemon's supervisor starts.

use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::vault_pass::PassIssuer;

use super::broker_host::VaultBrokerSlot;

/// The daemon's broker as the hub's pass issuer.
pub struct SupervisorPasses(pub Arc<VaultBrokerSlot>);

#[async_trait]
impl PassIssuer for SupervisorPasses {
    async fn issue(&self, principal: &str) -> Option<String> {
        self.0.mint_session_capability(principal).await
    }

    fn retire(&self, principal: String) {
        if !self
            .0
            .spawn_revocation(principal, String::new(), String::new())
        {
            tracing::warn!("The vault pass of a finished supervisor run was not revoked");
        }
    }
}
