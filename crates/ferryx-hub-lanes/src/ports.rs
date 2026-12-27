//! What the lane layer asks of the layers above it. `ferryx_hub_engine::install` provides the one
//! implementation of the process.
use std::sync::OnceLock;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::lanes::signals::SignalResult;
use crate::supervisor::settlement::{ClaimClose, Verification};
use crate::supervisor::{SupervisorError, SupervisorRuntime};

#[async_trait]
pub trait LanePorts: Send + Sync {
    /// Completes the goal a passed settlement closes.
    async fn complete_claim(
        &self,
        pool: &SqlitePool,
        rt: &SupervisorRuntime,
        lane: &str,
        close_at: DateTime<Utc>,
    ) -> crate::error::Result<ClaimClose>;

    /// Sends a refused goal claim back to its worker; `None` without a claim record.
    async fn reject_claim(
        &self,
        pool: &SqlitePool,
        rt: &SupervisorRuntime,
        lane: &str,
        reasons: &[String],
    ) -> Result<Option<Verification>, SupervisorError>;

    /// Writes the report of a settled goal to the conversation it came from, once per settle.
    async fn report_settled(
        &self,
        pool: &SqlitePool,
        rt: &SupervisorRuntime,
        goal_id: &str,
    ) -> Result<(), SupervisorError>;

    /// Hands a `cron_problem` lane event to the remediator; `false` without one.
    async fn cron_event(&self, body: &str, lead: &str) -> crate::error::Result<bool>;

    /// The checks of a cron remediation lane; `None` for any other lane.
    async fn cron_lane_checks(
        &self,
        pool: &SqlitePool,
        lane: &str,
    ) -> crate::error::Result<Option<Vec<SignalResult>>>;
}

static PORTS: OnceLock<&'static dyn LanePorts> = OnceLock::new();

/// Installs the process's implementation; the first call wins.
pub fn install(ports: &'static dyn LanePorts) {
    let _ = PORTS.set(ports);
}

/// # Panics
/// When no composition root installed the ports.
pub fn ports() -> &'static dyn LanePorts {
    let installed = PORTS.get().copied();
    #[cfg(any(test, feature = "test-support"))]
    let installed = installed.or(Some(&test_ports::NoUpperLayers));
    installed.expect("ferryx_hub_engine::install provides the lane ports first")
}

pub(crate) fn installed_model() -> std::sync::Arc<dyn crate::supervisor::model_turn::ModelTurn> {
    ferryx_hub_policy::ports::ports().installed_model()
}

/// The lane layer alone, for the tests of the crates below the composition root: no lane belongs
/// to a goal or to a cron remediation.
#[cfg(any(test, feature = "test-support"))]
mod test_ports {
    use super::*;

    pub struct NoUpperLayers;

    #[async_trait]
    impl LanePorts for NoUpperLayers {
        async fn complete_claim(
            &self,
            _: &SqlitePool,
            _: &SupervisorRuntime,
            _: &str,
            _: DateTime<Utc>,
        ) -> crate::error::Result<ClaimClose> {
            Ok(ClaimClose::NotGoal)
        }

        async fn reject_claim(
            &self,
            _: &SqlitePool,
            _: &SupervisorRuntime,
            _: &str,
            _: &[String],
        ) -> Result<Option<Verification>, SupervisorError> {
            Ok(None)
        }

        async fn report_settled(
            &self,
            _: &SqlitePool,
            _: &SupervisorRuntime,
            _: &str,
        ) -> Result<(), SupervisorError> {
            Ok(())
        }

        async fn cron_event(&self, _: &str, _: &str) -> crate::error::Result<bool> {
            Ok(false)
        }

        async fn cron_lane_checks(
            &self,
            _: &SqlitePool,
            _: &str,
        ) -> crate::error::Result<Option<Vec<SignalResult>>> {
            Ok(None)
        }
    }
}
