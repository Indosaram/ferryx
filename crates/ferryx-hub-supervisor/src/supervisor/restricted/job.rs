//! Scheduled agent jobs in `job` panes. Each run of a job is one turn of a fresh pane in the job's
//! folder: the run id is the request id of its message, the pane starts with the vault off and
//! the permission the unattended rules prove for the supervisor's agent, and the turn is
//! interrupted at the job's ceiling. The run's pane is recorded on its `cron_runs` row; once the
//! scheduler stored the run's result the pane of a run that succeeded is closed and that of a run
//! that failed is kept until the owner dismisses it ([`settle_job_pane`]). A run whose turn may
//! still be working never shares the agent with the job's next run: that one waits.
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use sqlx::SqlitePool;

use super::{cron_total_timeout, full_access, JOB_CUT, JOB_HELD, JOB_REFUSED};
use crate::chat::turn_outcome::{STOPPED, TURN_TIMED_OUT as TURN_TIMED_OUT_TEXT};
use crate::error::{HubError, Result};
use crate::supervisor::core_agent;
use crate::supervisor::model_turn::JobTurn;
use crate::supervisor::obligations::OwnerLanguage;
use crate::supervisor::pane_host::{
    AgentMemory, PaneActivity, PaneLauncher, PanePermission, PaneRole, TurnOutcome,
};
use crate::supervisor::run_queue::pane::{self as worker, Ended, WorkerSpec};
use crate::supervisor::run_queue::NO_PANES;
use ferryx_hub_proto::harness::{tool_args, unattended_preset, Unattendee};

/// The model of scheduled agent jobs: one turn per run in a `job` pane on this machine.
pub struct JobModel {
    pool: SqlitePool,
}

impl JobModel {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

const NO_AGENT: &str = "no supervisor agent is configured on this computer";

/// The agent scheduled jobs run: the supervisor's.
/// The pane agent jobs run on: the saved core choice, read as the agent it names when an earlier
/// build saved the agent host's harness id.
async fn job_agent(pool: &SqlitePool) -> Result<Option<String>> {
    Ok(core_agent::load_settings(pool)
        .await?
        .map(|settings| ferryx_hub_proto::harness::pane_agent(&settings.core.harness)))
}

/// The harness id and program of the agent jobs run on, for a script that calls an agent: the
/// owner's program for it, or the shipped program installed on this computer (mhc on PATH), else
/// the agent's command on the hub's PATH; nothing is downloaded. It reads only the saved choice and the registered programs, so it
/// does not wait for any agent host. The harness id is the one scripts were written against
/// ([`ferryx_hub_proto::harness::host_harness`]).
pub async fn job_program(pool: &SqlitePool) -> Option<(String, String)> {
    let agent = match job_agent(pool).await {
        Ok(agent) => agent?,
        Err(error) => {
            tracing::debug!(%error, "the agent of scripted jobs was not read");
            return None;
        }
    };
    let harness = ferryx_hub_proto::harness::host_harness(&agent);
    let registered = match crate::supervisor::harness_bins::current_bins(pool).await {
        Ok(bins) => bins.get(&harness).cloned(),
        Err(error) => {
            tracing::warn!(%error, "the registered agent programs were not read");
            None
        }
    };
    let program = registered.or_else(|| {
        [agent.as_str(), harness.as_str()]
            .into_iter()
            .find_map(crate::child_env::which)
            .map(|path| path.to_string_lossy().into_owned())
    })?;
    Some((harness, program))
}

/// Why a job on `agent` may not run now (a stop, a limit, a pinned model it lacks), else the
/// model the owner pinned for it.
async fn guarded(
    pool: &SqlitePool,
    agent: &str,
) -> Result<std::result::Result<Option<String>, String>> {
    if let Some(why) = crate::spend_guard::hold(pool, agent, None).await? {
        return Ok(Err(why));
    }
    crate::spend_guard::model_for(pool, None, agent, &[]).await
}

#[async_trait]
impl crate::lanes::kibitzer::ModelTurn for JobModel {
    async fn complete(&self, prompt: &str) -> Result<String> {
        self.complete_job(&JobTurn {
            job_id: "",
            run_id: None,
            prompt,
            model: None,
            toolsets: &[],
            cwd: None,
            timeout: None,
        })
        .await
    }

    async fn held(&self) -> Result<Option<String>> {
        let Some(agent) = job_agent(&self.pool).await? else {
            return Ok(Some(NO_AGENT.to_owned()));
        };
        let Some(launcher) = crate::supervisor::pane_host::job_launcher() else {
            return Ok(Some(NO_PANES.to_owned()));
        };
        if let Err(refusal) = launcher.host().check_agent(&agent, None, None) {
            return Ok(Some(refusal.to_string()));
        }
        Ok(guarded(&self.pool, &agent).await?.err())
    }

    async fn complete_with(
        &self,
        prompt: &str,
        model: Option<&str>,
        toolsets: &[String],
    ) -> Result<String> {
        self.complete_job(&JobTurn {
            job_id: "",
            run_id: None,
            prompt,
            model,
            toolsets,
            cwd: None,
            timeout: None,
        })
        .await
    }

    async fn complete_job(&self, job: &JobTurn<'_>) -> Result<String> {
        let launcher = crate::supervisor::pane_host::job_launcher()
            .ok_or_else(|| HubError::message(format!("{JOB_HELD}{NO_PANES}")))?;
        let ceiling = job.timeout.unwrap_or_else(|| {
            cron_total_timeout(
                crate::hub_env::var("OMON_OMO_CRON_TURN_TOTAL_TIMEOUT_SECS")
                    .ok()
                    .as_deref(),
            )
        });
        run_job(&self.pool, &launcher, job, ceiling).await
    }
}

/// The permission a job pane on `agent` gets: `auto` where the unattended rules prove it, else
/// read-only; `None` with the reason when neither is proven.
fn job_permission(agent: &str) -> std::result::Result<(PanePermission, &'static str), String> {
    let preset = unattended_preset(agent, Unattendee::Job)?;
    let read_only = unattended_preset(agent, Unattendee::Guest).ok();
    let permission = if read_only == Some(preset) {
        PanePermission::ReadOnly
    } else {
        PanePermission::Auto
    };
    Ok((permission, preset))
}

/// One run of a scheduled job in its pane, within `ceiling`.
pub async fn run_job(
    pool: &SqlitePool,
    launcher: &Arc<PaneLauncher>,
    job: &JobTurn<'_>,
    ceiling: std::time::Duration,
) -> Result<String> {
    let agent = job_agent(pool)
        .await?
        .ok_or_else(|| HubError::message(format!("{JOB_HELD}{NO_AGENT}")))?;
    let (permission, preset) =
        job_permission(&agent).map_err(|why| HubError::message(format!("{JOB_REFUSED}{why}")))?;
    // The job's tools are held on the agent's command line; a set the agent cannot be limited
    // to is refused rather than run with more than it was given.
    let args = tool_args(&agent, job.toolsets)
        .map_err(|why| HubError::message(format!("{JOB_REFUSED}{why}")))?;
    if let Err(refusal) = launcher.host().check_agent(&agent, job.model, None) {
        return Err(HubError::message(format!("{JOB_REFUSED}{refusal}")));
    }
    let pinned = guarded(pool, &agent)
        .await?
        .map_err(|why| HubError::message(format!("{JOB_HELD}{why}")))?;
    if let Some(busy) = still_working(pool, launcher, job.job_id).await? {
        return Err(HubError::message(format!(
            "{JOB_HELD}the previous run of this job is still working in its pane {busy}"
        )));
    }
    close_older_kept(pool, launcher, job.job_id).await?;
    let request = job
        .run_id
        .map(str::to_owned)
        .unwrap_or_else(|| format!("job-{}", uuid::Uuid::new_v4().simple()));
    let cwd = match job.cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir()?,
    };
    if !cwd.is_dir() {
        return Err(HubError::message(format!(
            "the job's folder {} does not exist",
            cwd.display()
        )));
    }
    let spec = WorkerSpec {
        request_id: request.clone(),
        agent: agent.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
        role: PaneRole::Job,
        // The pane is named after the job (its id is its name).
        title: if job.job_id.is_empty() {
            "scheduled job".to_owned()
        } else {
            job.job_id.to_owned()
        },
        env: std::collections::BTreeMap::new(),
        vault: false,
        // Jobs are the owner's: the agent remembers what it does in that folder.
        memory: AgentMemory::Folder,
        args,
        model: job.model.map(str::to_owned).or(pinned),
        effort: None,
        permission: Some(permission),
        resume: None,
        reuse: None,
        goal_id: None,
    };
    let mut pane = match worker::start(launcher, spec, job.prompt).await {
        worker::Start::Started(pane) => pane,
        worker::Start::Refused(error) => return Err(HubError::message(error.to_string())),
        worker::Start::Uncertain { pane, why } => {
            if let Some(pane) = pane {
                pane.keep();
                record_pane(pool, job.run_id, &pane, &cwd, "kept").await?;
            }
            return Err(HubError::message(format!("{JOB_CUT}{why}")));
        }
    };
    let mut cut_off = CutOff::new(Arc::clone(launcher), pool.clone(), &pane, job.run_id);
    if let Err(error) = record_pane(pool, job.run_id, &pane, &cwd, "open").await {
        if let Err(stop) = pane.stop().await {
            tracing::warn!(error = %stop, %request, "a job whose pane was not recorded was not stopped");
        }
        cut_off.disarm();
        return Err(error);
    }
    let ended = follow_job(pool, &mut pane, job.job_id, &request, ceiling).await;
    cut_off.disarm();
    let usage = match &ended {
        Ok(Ended::Settled(TurnOutcome::Finished { usage, .. })) => *usage,
        _ => None,
    };
    crate::supervisor::usage_limits::record_turn(pool, &request, None, &agent, usage).await?;
    let text = match ended {
        Ok(Ended::Settled(TurnOutcome::Finished { text, .. })) => text,
        Ok(Ended::Settled(TurnOutcome::Failed { code, message })) => {
            let limited = crate::spend_guard::observe_failure(pool, &agent, None, &message)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "a failed job was not read for a spend signal");
                    false
                });
            // A limit met during the turn ends a job that may have done part of its work.
            let lead = if limited { JOB_CUT } else { "" };
            return Err(HubError::message(format!("{lead}{code}: {message}")));
        }
        Ok(Ended::Settled(TurnOutcome::Stopped)) => return Err(HubError::message(STOPPED)),
        Ok(Ended::Settled(TurnOutcome::Unknown { reason })) => {
            return Err(HubError::message(format!(
                "{JOB_CUT}the result of the job's turn is not known: {}",
                reason.as_deref().unwrap_or("no reason given")
            )))
        }
        Ok(Ended::Settled(TurnOutcome::Running | TurnOutcome::PaneGone)) => {
            return Err(HubError::message(format!(
                "{JOB_CUT}the job's turn reported no end"
            )))
        }
        // 3b: the pane died under the turn (the daemon stopped): it may have done part of its
        // work, so it is cut short, which tells the owner once and never runs it again.
        Ok(Ended::Gone(why)) => {
            return Err(HubError::message(format!(
                "{JOB_CUT}{}: {why}",
                worker::PANE_GONE
            )))
        }
        Ok(Ended::TimedOut) => {
            // Interrupted at the ceiling by follow(): the job's own pane is closed as a stop, so
            // what its turn started in the background ends too, and only then recorded closed.
            if let Err(error) = stop_job_pane(
                pool,
                launcher,
                pane.session_id(),
                &request,
                job.run_id,
                true,
            )
            .await
            {
                tracing::warn!(%error, "the pane of a job past its ceiling was not stopped");
            }
            return Err(HubError::message(format!(
                "{TURN_TIMED_OUT_TEXT} ({}s)",
                ceiling.as_secs()
            )));
        }
        Ok(Ended::StartDialog(why)) => {
            // The owner could not be told: nothing of the job ran, its pane is stopped like one
            // past its ceiling, and the job is tried again at its next time.
            if let Err(error) = stop_job_pane(
                pool,
                launcher,
                pane.session_id(),
                &request,
                job.run_id,
                false,
            )
            .await
            {
                tracing::warn!(%error, "the pane of a job stopped on its agent's dialog was not stopped");
            }
            return Err(HubError::message(format!("{JOB_HELD}{why}")));
        }
        Err(why) => return Err(HubError::message(format!("{JOB_CUT}{why}"))),
    };
    let language = OwnerLanguage::detect(job.prompt);
    let silent = text.trim().is_empty()
        || crate::cron::is_cron_silence_response(text.trim())
        || !crate::cron::parse_wake_gate(text.trim());
    if full_access() && !silent {
        let note = match language {
            OwnerLanguage::Korean => format!("(전체 권한 대신 {preset} 권한으로 실행했어요.)"),
            OwnerLanguage::English => format!("(Ran with {preset} permissions, not full access.)"),
        };
        return Ok(format!("{}\n\n{note}", text.trim_end()));
    }
    Ok(text)
}

/// Follows the job's turn within `ceiling`. A dialog of the agent's own in front of the work
/// (M-1) is told to the owner and the same turn is followed on: once he answers it in the pane the
/// queue types the work, which runs once, and its result is the job's. A dialog that cannot be
/// told ends the follow as it was reported.
async fn follow_job(
    pool: &SqlitePool,
    pane: &mut worker::WorkerPane,
    job_id: &str,
    request: &str,
    ceiling: std::time::Duration,
) -> std::result::Result<Ended, String> {
    let until = tokio::time::Instant::now() + ceiling;
    loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        match pane.follow(Some(left)).await {
            Ok(Ended::StartDialog(why)) => {
                if let Err(error) =
                    crate::spend_guard::tell_job_dialog(pool, job_id, request, &why).await
                {
                    tracing::warn!(%error, request, "a job's start dialog was not told to the owner");
                    return Ok(Ended::StartDialog(why));
                }
            }
            ended => return ended,
        }
    }
}

/// The pane of an earlier run of `job_id` whose agent is still working, which the next run waits
/// for. A pane that cannot be read counts as working.
async fn still_working(
    pool: &SqlitePool,
    launcher: &Arc<PaneLauncher>,
    job_id: &str,
) -> Result<Option<String>> {
    if job_id.is_empty() {
        return Ok(None);
    }
    let panes: Vec<String> = sqlx::query_scalar(
        "SELECT pane_session FROM cron_runs
          WHERE job_id = ? AND pane_session IS NOT NULL AND pane_state IN ('open', 'kept')",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await?;
    for pane in panes {
        match launcher.host().read(&pane).await {
            Ok(None) => mark_gone(pool, &pane).await?,
            Ok(Some(reading)) => {
                if reading.agent_alive()
                    && matches!(
                        reading.activity,
                        PaneActivity::Working | PaneActivity::Unknown
                    )
                {
                    return Ok(Some(pane));
                }
            }
            Err(error) => {
                tracing::warn!(%error, pane, "the pane of an earlier job run was not read");
                return Ok(Some(pane));
            }
        }
    }
    Ok(None)
}

/// Closes the panes earlier failed runs of `job_id` kept for the owner, all but the newest: a job
/// that keeps failing leaves one idle agent for him to read, not one per run. Called once no
/// earlier run still works ([`still_working`]); a pane that does not close stays kept.
async fn close_older_kept(
    pool: &SqlitePool,
    launcher: &Arc<PaneLauncher>,
    job_id: &str,
) -> Result<()> {
    if job_id.is_empty() {
        return Ok(());
    }
    let kept: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, pane_session FROM cron_runs
          WHERE job_id = ? AND pane_session IS NOT NULL AND pane_state = 'kept'
          ORDER BY started_at DESC, rowid DESC",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await?;
    for (run_id, session) in kept.into_iter().skip(1) {
        match launcher.close(&session).await {
            Ok(()) => mark_gone(pool, &session).await?,
            Err(error) => {
                tracing::warn!(%error, run_id, "an older kept job pane was not closed");
            }
        }
    }
    Ok(())
}

async fn mark_gone(pool: &SqlitePool, pane: &str) -> Result<()> {
    sqlx::query("UPDATE cron_runs SET pane_state = 'closed' WHERE pane_session = ?")
        .bind(pane)
        .execute(pool)
        .await?;
    Ok(())
}

async fn record_pane(
    pool: &SqlitePool,
    run_id: Option<&str>,
    pane: &worker::WorkerPane,
    cwd: &Path,
    state: &str,
) -> Result<()> {
    let Some(run_id) = run_id else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE cron_runs SET pane_session = ?, pane_guard = ?, pane_cwd = ?, pane_state = ?
          WHERE id = ?",
    )
    .bind(pane.session_id())
    .bind(pane.guard_id())
    .bind(cwd.to_string_lossy())
    .bind(state)
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// A job whose run is dropped before its turn ended (the owner stopped everything, or the hub is
/// ending) has its turn interrupted; the pane stays for the owner.
struct CutOff {
    armed: Arc<
        Mutex<
            Option<(
                Arc<PaneLauncher>,
                SqlitePool,
                String,
                String,
                Option<String>,
            )>,
        >,
    >,
}

impl CutOff {
    fn new(
        launcher: Arc<PaneLauncher>,
        pool: SqlitePool,
        pane: &worker::WorkerPane,
        run_id: Option<&str>,
    ) -> Self {
        Self {
            armed: Arc::new(Mutex::new(Some((
                launcher,
                pool,
                pane.session_id().to_owned(),
                pane.request().to_owned(),
                run_id.map(str::to_owned),
            )))),
        }
    }

    fn disarm(&mut self) {
        self.armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

impl Drop for CutOff {
    fn drop(&mut self) {
        let Some((launcher, pool, session, request, run_id)) = self
            .armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        // A runtime that is being torn down takes no new task.
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!(
                session,
                "a job cut off with its runtime was not interrupted"
            );
            return;
        }
        let held = crate::runs::hold_run();
        crate::running_bot::spawn(async move {
            let _held = held;
            if let Err(error) = stop_job_pane(
                &pool,
                &launcher,
                &session,
                &request,
                run_id.as_deref(),
                false,
            )
            .await
            {
                tracing::warn!(%error, session, "a job that was cut off was not stopped");
            }
        });
    }
}

/// Closes the pane of `run_id` once its result is stored when the run succeeded, and keeps it
/// for the owner otherwise. A run without a pane, or whose pane is settled, is left alone; so is
/// the pane of a succeeded run while no `launcher` is up, which [`reconcile_job_panes`] closes.
pub async fn settle_job_pane(
    pool: &SqlitePool,
    launcher: Option<&PaneLauncher>,
    run_id: &str,
) -> Result<()> {
    let row: Option<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT status, pane_session, pane_state FROM cron_runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let Some((status, Some(session), Some(state))) = row else {
        return Ok(());
    };
    if state != "open" || status == "running" {
        return Ok(());
    }
    let next = if status == "succeeded" {
        let Some(launcher) = launcher else {
            return Ok(());
        };
        match launcher.close(&session).await {
            Ok(()) => "closed",
            Err(error) => {
                tracing::warn!(%error, run_id, "a finished job's pane was not closed; it is left for the owner");
                "kept"
            }
        }
    } else {
        "kept"
    };
    sqlx::query("UPDATE cron_runs SET pane_state = ? WHERE id = ?")
        .bind(next)
        .bind(run_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Interrupts the turns of `run_ids` that a recovery failed (their owner is gone, their lease ran
/// out, their process abandoned them); their panes stay for the owner. Returns the runs whose
/// turn could not be told to stop.
pub async fn interrupt_job_panes(
    pool: &SqlitePool,
    launcher: Option<&PaneLauncher>,
    run_ids: &[String],
) -> Result<Vec<String>> {
    let mut failed = Vec::new();
    for run_id in run_ids {
        let session: Option<Option<String>> = sqlx::query_scalar(
            "SELECT pane_session FROM cron_runs WHERE id = ? AND pane_state = 'open'",
        )
        .bind(run_id)
        .fetch_optional(pool)
        .await?;
        let Some(session) = session.flatten() else {
            continue;
        };
        let Some(launcher) = launcher else {
            failed.push(run_id.clone());
            continue;
        };
        if let Err(error) =
            stop_job_pane(pool, launcher, &session, run_id, Some(run_id), false).await
        {
            tracing::warn!(%error, run_id, "the pane of a recovered job was not stopped");
            failed.push(run_id.clone());
        }
    }
    Ok(failed)
}

/// How long a stopped job's turn may take to end on its interrupt before its pane is closed.
const JOB_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Stops a job's own pane like a worker pane: the interrupt, a bounded wait for the turn to end,
/// then the pane's close as a stop, which ends what the turn started in the background too. The
/// run's pane is recorded closed only once that close succeeded.
async fn stop_job_pane(
    pool: &SqlitePool,
    launcher: &PaneLauncher,
    session: &str,
    request: &str,
    run_id: Option<&str>,
    interrupted: bool,
) -> std::result::Result<(), String> {
    let host = launcher.host();
    let stop_request = format!("{request}:stop");
    // A turn already interrupted (the ceiling's follow()) is not interrupted twice. Keys that
    // could not be sent leave the close to end the work. The wait returns at once for a turn
    // that already ended, so a job without background work does not wait the bound.
    let keyed = if interrupted {
        Ok(())
    } else {
        host.interrupt(session, &stop_request).await
    };
    match keyed {
        Ok(()) => {
            if let Err(error) = host.wait_result(session, request, JOB_STOP_WAIT).await {
                tracing::debug!(%error, session, "a stopped job's turn gave no result; its pane closes anyway");
            }
        }
        Err(error) => {
            tracing::warn!(%error, session, "a stopped job's interrupt failed; its pane is closed anyway")
        }
    }
    launcher
        .stop(session)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(run_id) = run_id {
        sqlx::query("UPDATE cron_runs SET pane_state = 'closed' WHERE id = ?")
            .bind(run_id)
            .execute(pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Brings the job panes of earlier runs in line once a launcher is up: the pane of a run whose
/// result was stored before its pane was settled is settled now, and the guards of the panes
/// kept for the owner are taken over. A pane the owner dismissed meanwhile is recorded closed.
pub async fn reconcile_job_panes(pool: &SqlitePool, launcher: &PaneLauncher) -> Result<()> {
    let settled: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM cron_runs WHERE pane_state = 'open' AND status <> 'running'",
    )
    .fetch_all(pool)
    .await?;
    for run_id in settled {
        settle_job_pane(pool, Some(launcher), &run_id).await?;
    }
    let kept: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, pane_session, pane_guard, pane_cwd FROM cron_runs
          WHERE pane_state = 'kept' AND pane_session IS NOT NULL AND pane_guard IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    for (run_id, session, guard, cwd) in kept {
        let between_turns: crate::supervisor::command_guard::LiveRequest = Arc::new(|| None);
        match launcher
            .adopt(
                &session,
                &guard,
                cwd.as_deref().unwrap_or_default(),
                None,
                between_turns,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => mark_gone(pool, &session).await?,
            Err(error) => {
                tracing::warn!(%error, run_id, "the guard of a kept job pane was not renewed");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
