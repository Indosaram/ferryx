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
    *PORTS
        .get()
        .expect("ferryx_hub_engine::install provides the supervisor ports first")
}
