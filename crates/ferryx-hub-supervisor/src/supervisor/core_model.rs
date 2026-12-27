//! One-shot model turns on the supervisor core, for the judge, the kibitzer and the brief phraser.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::core_agent::{self, SupervisorCore, TURN_TIMED_OUT};
use crate::error::{HubError, Result};
use crate::lanes::kibitzer::ModelTurn;
use crate::supervisor::fault::{TurnContext, TurnFault};

/// How long the judge's model turn may run when its caller names no deadline.
pub const JUDGE_DEADLINE: Duration = Duration::from_secs(10 * 60);

/// [`ModelTurn`] over [`SupervisorCore::decide`]. Every turn is a fresh thread, and a turn that
/// cannot run is returned to the caller; no other model answers in its place.
pub struct CoreModel {
    core: Arc<dyn SupervisorCore>,
    deadline: Duration,
}

impl CoreModel {
    /// `deadline` bounds each turn whose caller names none.
    pub fn new(core: Arc<dyn SupervisorCore>, deadline: Duration) -> Self {
        Self { core, deadline }
    }
}

#[async_trait]
impl ModelTurn for CoreModel {
    async fn complete(&self, prompt: &str) -> Result<String> {
        self.core.decide(prompt, self.deadline).await
    }

    async fn complete_typed(
        &self,
        prompt: &str,
        context: TurnContext,
        deadline: Option<Duration>,
    ) -> std::result::Result<String, TurnFault> {
        let role = match context {
            TurnContext::Fresh => "convergence",
            TurnContext::Retained => "decision",
        };
        let judgment = self.core.decide(prompt, deadline.unwrap_or(self.deadline));
        crate::usage::with_role(role, judgment)
            .await
            .map_err(|error| match error {
                HubError::Agent {
                    code: TURN_TIMED_OUT,
                    ..
                } => TurnFault::TimedOut,
                error => TurnFault::Other(error),
            })
    }

    fn is_supervisor_engine(&self) -> bool {
        true
    }
}

/// The core as it is at the time of each call, for a holder built before the core starts.
pub struct InstalledModel;

#[async_trait]
impl ModelTurn for InstalledModel {
    async fn complete(&self, prompt: &str) -> Result<String> {
        let model = configured_model().ok_or_else(|| HubError::Agent {
            code: core_agent::CORE_STOPPED,
            message: "the supervisor core is not running".to_owned(),
        })?;
        model.complete(prompt).await
    }
}

/// The judge's model in the process that runs the supervisor core; `None` in any other.
pub fn configured_model() -> Option<Arc<dyn ModelTurn>> {
    core_agent::installed()
        .map(|core| Arc::new(CoreModel::new(core, JUDGE_DEADLINE)) as Arc<dyn ModelTurn>)
}
