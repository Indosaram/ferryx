//! Session recovery foundation (plan todo 4: D2, D4, G4, G5): the small seams the recovery
//! scheduler is built on, kept separate so each can be faked in tests without a wall clock,
//! a database or a daemon.
//!
//! - [`Clock`]: the time source; tests use a fake one and never sleep.
//! - [`PauseGate`]: whether the owner paused the supervisor. Recovery never acts while paused.
//! - [`RecoveryEscalations`]: where a session the supervisor cannot recover on its own is
//!   handed to the owner, and where that hand-off is withdrawn once the session is healthy.
//! - [`LoopRetry`]: how a goal-loop lane that was waiting on a failed worker is retried.
//! - [`RecoveryDeps`]: every collaborator the scheduler needs, as trait objects.
use std::sync::Arc;

use async_trait::async_trait;

use super::autonomy::DecisionGate;
use super::panel_contract::{
    ActionLog, Escalation, FleetSession, HealthClassifier, RuleStore, SessionControl, SessionRef,
};
use crate::error::Result;
use crate::meta::mhc_supervisor::FleetSource;

#[cfg(test)]
mod tests;

/// Incident-key prefix of a goal pass deferred by the supervisor's own usage limit.
pub const GOAL_QUOTA_PREFIX: &str = "recovery:goalquota:";

mod scheduler;
pub use scheduler::{resume_for, CardError, RecoveryScheduler, Refusal, BUDGET_MS, CARD_PREFIX};

/// Wall clock in epoch milliseconds.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// Whether the owner paused the supervisor.
#[async_trait]
pub trait PauseGate: Send + Sync {
    /// `true` while paused. A pause flag that cannot be read counts as paused.
    async fn paused(&self) -> bool;
    async fn session_paused(&self, _session: &SessionRef) -> bool { self.paused().await }
    async fn lane_paused(&self, _lane: &str) -> bool { self.paused().await }
    async fn observe_held(&self, _session: &FleetSession) -> bool { false }
}

#[async_trait]
impl PauseGate for DecisionGate {
    async fn paused(&self) -> bool {
        DecisionGate::paused(self).await
    }
    async fn session_paused(&self, session: &SessionRef) -> bool {
        DecisionGate::session_paused(self, session).await
    }
    async fn lane_paused(&self, lane: &str) -> bool {
        self.paused().await || super::hold::lane_held(self.pool(), lane).await.unwrap_or(true)
    }
    async fn observe_held(&self, session: &FleetSession) -> bool {
        super::hold::observe(self.pool(), session).await.unwrap_or(false)
    }
}

/// The owner-facing decisions recovery raises and withdraws.
pub trait RecoveryEscalations: Send + Sync {
    /// Raise `escalation` for its session, replacing a recovery escalation already open for it.
    fn open(&self, escalation: Escalation);
    /// Withdraw the recovery escalation of `session`, if one is open.
    fn resolve(&self, session: &SessionRef);
}

/// Retries a goal-loop lane whose worker was recovered.
#[async_trait]
pub trait LoopRetry: Send + Sync {
    async fn retry(&self, lane_key: &str) -> Result<()>;

    /// Like [`Self::retry`], but says whether a lane was actually resumed. The default treats
    /// every successful retry as a resume; an implementation that can tell a lane with no
    /// goal to run apart overrides it, so recovery never claims a resume that did not happen.
    async fn retry_outcome(&self, lane_key: &str) -> Result<RetryOutcome> {
        self.retry(lane_key).await.map(|()| RetryOutcome::Resumed)
    }

    /// Recovery gave up on `lane_key` after its bounded retries: hand the lane back to the
    /// loop's own stop path (blocked as degraded) so it is not left Working with nothing
    /// watching it. The default does nothing.
    async fn give_up(&self, _lane_key: &str, _detail: &str) -> Result<()> {
        Ok(())
    }
}

/// What a goal-lane retry did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryOutcome {
    /// The lane's goal loop ran again.
    Resumed,
    /// The lane has no goal to run (no contract, or the loop is off): nothing was resumed.
    NothingToResume,
    /// The loop ran but stopped the lane (degraded supervisor, unavailable judge, a stop
    /// rule): the lane was not resumed. Carries the stop reason.
    Stopped(String),
}

/// Everything the recovery scheduler works with.
pub struct RecoveryDeps {
    pub fleet: Arc<dyn FleetSource>,
    pub control: Arc<dyn SessionControl>,
    pub rules: Arc<dyn RuleStore>,
    pub log: Arc<dyn ActionLog>,
    pub classifier: Arc<dyn HealthClassifier>,
    pub clock: Arc<dyn Clock>,
    pub pause: Arc<dyn PauseGate>,
    pub escalations: Arc<dyn RecoveryEscalations>,
}
