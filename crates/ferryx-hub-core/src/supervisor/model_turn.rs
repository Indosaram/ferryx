//! The one model turn every hub feature runs through.
use async_trait::async_trait;

use crate::error::Result;

/// One scheduled agent job's turn: what [`ModelTurn::complete_job`] is given.
#[derive(Debug, Clone, Copy)]
pub struct JobTurn<'a> {
    pub job_id: &'a str,
    /// The `cron_runs` row of this run; its id is the request id of the turn.
    pub run_id: Option<&'a str>,
    pub prompt: &'a str,
    /// The Hermes model id of the job.
    pub model: Option<&'a str>,
    /// The job's `enabled_toolsets`.
    pub toolsets: &'a [String],
    /// The folder the job works in; `None` is the hub's own.
    pub cwd: Option<&'a std::path::Path>,
    /// The job's own `timeout_secs`; `None` leaves the turn to the cron turn ceiling.
    pub timeout: Option<std::time::Duration>,
}

/// One model turn. The production backends are in `supervisor::core_model` and
/// `supervisor::restricted`.
#[async_trait]
pub trait ModelTurn: Send + Sync {
    async fn complete(&self, prompt: &str) -> Result<String>;

    /// Why no turn can run now (a stop, a limit, no core yet), asked before a job's script runs.
    async fn held(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Cron agent jobs pass the Hermes model id and `enabled_toolsets`.
    /// The default ignores both and runs [`Self::complete`].
    async fn complete_with(
        &self,
        prompt: &str,
        model: Option<&str>,
        toolsets: &[String],
    ) -> Result<String> {
        let _ = (model, toolsets);
        self.complete(prompt).await
    }

    /// A scheduled agent job's turn. The default runs [`Self::complete_with`]; the job backend
    /// runs it in a `job` pane of the job's folder and records the pane on the run.
    async fn complete_job(&self, job: &JobTurn<'_>) -> Result<String> {
        self.complete_with(job.prompt, job.model, job.toolsets)
            .await
    }

    /// Typed turn for the supervisor judge. A backend that can name its failure (the retained
    /// mhc supervisor) returns [`TurnFault::Supervisor`](crate::supervisor::fault::TurnFault) and
    /// honors `context`; the default runs [`Self::complete`] and reports a legacy error.
    ///
    /// `deadline` bounds the whole call. It is the callee's to enforce: a caller that drops the
    /// turn at its own timeout looks like a cancellation to the engine, and the failure is lost.
    async fn complete_typed(
        &self,
        prompt: &str,
        context: crate::supervisor::fault::TurnContext,
        deadline: Option<std::time::Duration>,
    ) -> std::result::Result<String, crate::supervisor::fault::TurnFault> {
        use crate::supervisor::fault::TurnFault;
        let _ = context;
        let turn = self.complete(prompt);
        match deadline {
            Some(limit) => tokio::time::timeout(limit, turn)
                .await
                .map_err(|_| TurnFault::TimedOut)?,
            None => turn.await,
        }
        .map_err(TurnFault::Other)
    }

    /// True only for the retained mhc supervisor engine. The judge then skips the
    /// typesafe-judge breaker and the omo fallback daily cap (neither is this engine's), does
    /// not count its calls toward that cap, and applies only an explicitly configured
    /// supervisor budget, reported as a typed fault.
    fn is_supervisor_engine(&self) -> bool {
        false
    }
}
