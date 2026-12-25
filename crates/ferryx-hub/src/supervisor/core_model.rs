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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::core_agent::{CoreStatus, TurnReply, TurnRequest};
    use super::super::scope::ConversationScope;
    use super::*;

    /// Fails every judgment with `code` and keeps the deadline it was given.
    struct Failing {
        code: &'static str,
        deadlines: Mutex<Vec<Duration>>,
    }

    #[async_trait]
    impl SupervisorCore for Failing {
        async fn turn(&self, _: &ConversationScope, _: u64, _: TurnRequest) -> Result<TurnReply> {
            Err(HubError::message("this core only judges"))
        }

        async fn decide(&self, _: &str, deadline: Duration) -> Result<String> {
            self.deadlines.lock().unwrap().push(deadline);
            Err(HubError::Agent {
                code: self.code,
                message: "no judgment".to_owned(),
            })
        }

        async fn stop(&self, _: &ConversationScope) -> Result<()> {
            Ok(())
        }

        async fn models(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        async fn readiness(&self) -> Result<CoreStatus> {
            Ok(CoreStatus::default())
        }
    }

    #[tokio::test]
    async fn a_failed_judgment_reaches_the_caller_with_its_kind() {
        let limit = Duration::from_secs(7);
        for (code, timed_out) in [(TURN_TIMED_OUT, true), (core_agent::CORE_STOPPED, false)] {
            let core = Arc::new(Failing {
                code,
                deadlines: Mutex::default(),
            });
            let model = CoreModel::new(core.clone(), limit);
            let fault = model
                .complete_typed("judge", TurnContext::Fresh, None)
                .await
                .unwrap_err();
            assert_eq!(matches!(fault, TurnFault::TimedOut), timed_out);
            assert!(model.complete("judge").await.is_err());
            assert_eq!(*core.deadlines.lock().unwrap(), [limit, limit]);
        }
    }
}
