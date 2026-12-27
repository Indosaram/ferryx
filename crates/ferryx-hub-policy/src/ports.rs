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

    /// The one-shot jobs whose run was skipped and is tried again, each with why.
    async fn held_once_jobs(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<Vec<(String, String)>>;
}

static PORTS: OnceLock<&'static dyn PolicyPorts> = OnceLock::new();

/// Installs the process's implementation; the first call wins.
pub fn install(ports: &'static dyn PolicyPorts) {
    let _ = PORTS.set(ports);
}

/// # Panics
/// When no composition root installed the ports.
pub fn ports() -> &'static dyn PolicyPorts {
    let installed = PORTS.get().copied();
    #[cfg(any(test, feature = "test-support"))]
    let installed = installed.or(Some(&test_ports::NoUpperLayers));
    installed.expect("ferryx_hub_engine::install provides the policy ports first")
}

/// The policy layer alone, for the tests of the crates below the composition root.
#[cfg(any(test, feature = "test-support"))]
mod test_ports {
    use super::*;
    use crate::error::HubError;

    pub struct NoUpperLayers;

    struct NoModel;

    #[async_trait]
    impl ModelTurn for NoModel {
        async fn complete(&self, _: &str) -> Result<String> {
            Err(HubError::message("no supervisor core runs in this test"))
        }
    }

    #[async_trait]
    impl PolicyPorts for NoUpperLayers {
        fn configured_model(&self) -> Option<Arc<dyn ModelTurn>> {
            None
        }

        fn installed_model(&self) -> Arc<dyn ModelTurn> {
            Arc::new(NoModel)
        }

        async fn owner_command(&self, _: &SqlitePool, _: &str) -> Option<String> {
            None
        }

        async fn reconcile_uncertain_reports(&self, _: &SqlitePool) -> Result<()> {
            Ok(())
        }

        async fn drain_deferred_attachments(&self, _: &SqlitePool) -> Result<()> {
            Ok(())
        }

        async fn reconcile_report_cards(&self, _: &SqlitePool) -> Result<()> {
            Ok(())
        }

        async fn held_once_jobs(
            &self,
            _: &mut sqlx::SqliteConnection,
        ) -> Result<Vec<(String, String)>> {
            Ok(Vec::new())
        }
    }
}
