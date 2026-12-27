//! What the messengers ask of `ferryx-hub-ops`, their sibling. `ferryx_hub_engine::install`
//! provides the one implementation of the process.
use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::chat::notice::ClickReply;
use crate::chat::router::Inbound;
use crate::error::Result;

#[async_trait]
pub trait ChatPorts: Send + Sync {
    /// Records a message someone other than the owner sent, for inbox triage.
    async fn note_inbound(
        &self,
        pool: &SqlitePool,
        inbound: &Inbound,
        owner_id: &str,
    ) -> Result<()>;

    /// Handles a click on an inbox card; `None` when the payload is another card's.
    async fn inbox_card_click(
        &self,
        pool: &SqlitePool,
        payload: &Value,
        owner_id: &str,
    ) -> Result<Option<ClickReply>>;

    /// One line per enabled scheduled job, for `/status`.
    async fn schedule_health_lines(&self, pool: &SqlitePool) -> Result<Vec<String>>;
}

static PORTS: OnceLock<&'static dyn ChatPorts> = OnceLock::new();

/// Installs the process's implementation; the first call wins.
pub fn install(ports: &'static dyn ChatPorts) {
    let _ = PORTS.set(ports);
}

/// # Panics
/// When no composition root installed the ports.
pub fn ports() -> &'static dyn ChatPorts {
    let installed = PORTS.get().copied();
    #[cfg(test)]
    let installed = installed.or(Some(&test_ports::NoOps));
    installed.expect("ferryx_hub_engine::install provides the chat ports first")
}

/// The messengers without inbox or schedule, for this crate's unit tests.
#[cfg(test)]
mod test_ports {
    use super::*;

    pub struct NoOps;

    #[async_trait]
    impl ChatPorts for NoOps {
        async fn note_inbound(&self, _: &SqlitePool, _: &Inbound, _: &str) -> Result<()> {
            Ok(())
        }

        async fn inbox_card_click(
            &self,
            _: &SqlitePool,
            _: &Value,
            _: &str,
        ) -> Result<Option<ClickReply>> {
            Ok(None)
        }

        async fn schedule_health_lines(&self, _: &SqlitePool) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }
}
