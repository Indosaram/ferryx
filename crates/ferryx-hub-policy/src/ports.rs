//! What the policy layer asks of the layers above it. `ferryx_hub_engine::install` provides the
//! one implementation of the process.
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::error::Result;
use crate::supervisor::model_turn::ModelTurn;

#[async_trait]
pub trait PolicyPorts: Send + Sync {
    /// The judge's model in the process that runs the supervisor core; `None` in any other.
    fn configured_model(&self) -> Option<Arc<dyn ModelTurn>>;

    /// The core as it is at the time of each call, for a holder built before the core starts.
    fn installed_model(&self) -> Arc<dyn ModelTurn>;

    /// Runs `text` when it is one of the owner's direct commands and returns the reply.
    async fn owner_command(&self, pool: &SqlitePool, text: &str) -> Option<String>;

    /// Settles goal reports whose post has no recorded receipt by reading their thread.
    async fn reconcile_uncertain_reports(&self, pool: &SqlitePool) -> Result<()>;

    /// Sends the report attachments a busy report deferred.
    async fn drain_deferred_attachments(&self, pool: &SqlitePool) -> Result<()>;

    /// Brings posted report cards to their desired content.
    async fn reconcile_report_cards(&self, pool: &SqlitePool) -> Result<()>;
}

static PORTS: OnceLock<&'static dyn PolicyPorts> = OnceLock::new();

/// Installs the process's implementation; the first call wins.
pub fn install(ports: &'static dyn PolicyPorts) {
    let _ = PORTS.set(ports);
}

/// # Panics
/// When no composition root installed the ports.
pub fn ports() -> &'static dyn PolicyPorts {
    *PORTS
        .get()
        .expect("ferryx_hub_engine::install provides the policy ports first")
}
