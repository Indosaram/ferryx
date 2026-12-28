//! What the supervisor asks of the layers above it. `ferryx_hub_engine::install` provides the one
//! implementation of the process.
use std::sync::OnceLock;

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::error::Result;

#[async_trait]
pub trait SupervisorPorts: Send + Sync {
    /// Why a cron goal on `lane` may not publish yet; `None` when it may, or is no cron goal.
    async fn cron_publish_hold(&self, pool: &SqlitePool, lane: &str) -> Result<Option<String>>;
}

static PORTS: OnceLock<&'static dyn SupervisorPorts> = OnceLock::new();

/// Installs the process's implementation; the first call wins.
pub fn install(ports: &'static dyn SupervisorPorts) {
    let _ = PORTS.set(ports);
}

/// # Panics
/// When no composition root installed the ports.
pub fn ports() -> &'static dyn SupervisorPorts {
    let installed = PORTS.get().copied();
    #[cfg(any(test, feature = "test-support"))]
    let installed = installed.or(Some(&test_ports::NoUpperLayers));
    installed.expect("ferryx_hub_engine::install provides the supervisor ports first")
}

/// The supervisor layer alone, for the tests of the crates below the composition root: no lane
/// belongs to a cron remediation.
#[cfg(any(test, feature = "test-support"))]
mod test_ports {
    use super::*;

    pub struct NoUpperLayers;

    #[async_trait]
    impl SupervisorPorts for NoUpperLayers {
        async fn cron_publish_hold(&self, _: &SqlitePool, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
    }
}
