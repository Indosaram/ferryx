//! Turns nobody with the owner's rights sent: a guest's message and a scheduled job. They run on
//! the core's harness under the preset [`unattended_preset`] proves, with no MCP server, so they
//! reach no orchestration tools, no owner memory and no supervisor role.

use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;

use super::core_agent::{self, AgentCore, CoreChoice, TURN_TIMED_OUT};
use super::obligations::OwnerLanguage;
use super::orchestration::{RunEnd, RunEvent, RunRequest};
use crate::chat::turn_outcome::{
    TurnOutcome, PROVIDER_FAILURE_BEFORE_EFFECTS, STOPPED, TRANSPORT_LOST_MID_TURN,
    TURN_TIMED_OUT as TURN_TIMED_OUT_TEXT,
};
use crate::error::{HubError, Result};
use ferryx_hub_proto::harness::{tool_args, unattended_preset, Unattendee};

/// Leads the error of a job that cannot run with the rights it is allowed.
pub const JOB_REFUSED: &str = "job refused: ";
/// Leads the error of a job that a stop, a limit or a fence kept from running this time.
pub const JOB_HELD: &str = "job held: ";
/// `TurnOutcome::turn_id` of a guest turn that did not run: its text only says so.
pub const HELD_TURN: &str = "held";
/// Cron turns use a tighter whole-turn ceiling (default 600s).
pub const CRON_TURN_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// How a restricted turn may run on this hub now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    who: Unattendee,
    harness: String,
    preset: &'static str,
    args: Vec<String>,
}

impl Plan {
    /// Names everything a kept thread was created with; a thread is continued only under the
    /// same key.
    pub fn key(&self) -> String {
        format!("{}|{}|{}", self.harness, self.preset, self.args.join(" "))
    }
}

/// The plan of a turn of `who` limited to `toolsets`, or why it is refused.
pub async fn plan(core: &AgentCore, who: Unattendee, toolsets: &[String]) -> Result<Plan> {
    let harness = core.settings().await?.core.harness;
    let preset = unattended_preset(&harness, who).map_err(HubError::message)?;
    let args = tool_args(&harness, toolsets).map_err(HubError::message)?;
    Ok(Plan {
        who,
        harness,
        preset,
        args,
    })
}

/// One restricted turn.
#[derive(Debug)]
pub struct RestrictedTurn {
    /// Put in front of the prompt of a new thread; a continued thread already has them.
    pub instructions: Option<String>,
    pub prompt: String,
    pub cwd: String,
    /// A thread an earlier turn of the same [`Plan::key`] left behind.
    pub thread: Option<String>,
    pub model: Option<String>,
    pub deadline: Duration,
    /// The language the hub's own lines are written in: that of the message answered.
    pub language: OwnerLanguage,
    /// Receives what the agent says between tool calls.
    pub progress: Option<mpsc::UnboundedSender<String>>,
    /// The chat session, so `/omo-stop` and `/omo-steer` reach this turn.
    pub session: Option<String>,
}

/// Runs `turn` as `plan` allows. The outcome's thread is empty when the harness cannot
/// continue one.
pub async fn run(core: &AgentCore, plan: &Plan, turn: RestrictedTurn) -> Result<TurnOutcome> {
    let pinned = match core.guarded(&plan.harness).await? {
        Ok(model) => model,
        Err(why) => return held(core, plan, &turn, why).await,
    };
    let host = core.host();
    let resumable = host
        .listing()
        .await?
        .into_iter()
        .any(|info| info.id == plan.harness && info.resume);
    let choice = core
        .chosen(&CoreChoice {
            harness: plan.harness.clone(),
            model: pinned.or_else(|| turn.model.clone()),
        })
        .await;
    let mut log = core.call_log(
        crate::usage::current_role().unwrap_or("conversation"),
        &turn.prompt,
    );
    log.ran_on(&choice);
    let mut request = RunRequest {
        run_id: uuid::Uuid::new_v4().to_string(),
        harness_id: plan.harness.clone(),
        model: choice.model.clone(),
        cwd: turn.cwd.clone(),
        prompt: turn.prompt.clone(),
        thread: turn.thread.clone(),
        image_paths: Vec::new(),
        env: Vec::new(),
        permission: None,
        effort: None,
        vault_access: false,
    };
    let mut resumed = request.thread.is_some();
    let mut started = None;
    if resumed {
        match host.run_with_mcp(request.clone(), &[]).await {
            Ok(receiver) => started = Some(receiver),
            Err(error) => {
                tracing::warn!(%error, "the restricted thread was not continued");
                resumed = false;
                request.run_id = uuid::Uuid::new_v4().to_string();
            }
        }
    }
    let mut receiver = match started {
        Some(receiver) => receiver,
        None => {
            request.thread = None;
            if let Some(instructions) = &turn.instructions {
                request.prompt = format!("{instructions}\n\n{}", turn.prompt);
            }
            request.permission = Some(plan.preset.to_owned());
            match host.run_with_args(request.clone(), &plan.args).await {
                Ok(receiver) => receiver,
                Err(error) => {
                    log.end("failed").await;
                    core.observe_failed(&plan.harness, &error.to_string()).await;
                    return match core.guarded(&plan.harness).await? {
                        Err(why) => held(core, plan, &turn, why).await,
                        Ok(_) => Err(error),
                    };
                }
            }
        }
    };
    let mut cancel = turn
        .session
        .as_deref()
        .and_then(crate::chat::turns::cancelled);
    let deadline = tokio::time::Instant::now() + turn.deadline;
    let mut thread = String::new();
    let mut response = String::new();
    // What was said since the last tool call: the reply, when the turn ends on it.
    let mut said = String::new();
    let mut delivered = 0;
    let mut tool_calls = 0;
    let mut refused: Vec<String> = Vec::new();
    // The harness asked to spend: the turn ends and nobody is shown the offer.
    let mut offered = None;
    let failure = loop {
        let stop = async {
            match cancel.as_mut() {
                Some(cancel) => cancel.wait_for(|stop| *stop).await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let event = tokio::select! {
            event = tokio::time::timeout_at(deadline, receiver.recv()) => event,
            true = stop => {
                interrupt(core, &thread).await;
                break Some(("cancelled", STOPPED.to_owned()));
            }
        };
        let event = match event {
            Ok(Some(event)) => event,
            Ok(None) => break Some(("failed", TRANSPORT_LOST_MID_TURN.to_owned())),
            Err(_) => {
                interrupt(core, &thread).await;
                break Some(("timeout", TURN_TIMED_OUT_TEXT.to_owned()));
            }
        };
        match event {
            RunEvent::Started { thread: id } => {
                if let Some(session) = &turn.session {
                    crate::chat::turns::started(session, &id, false);
                }
                thread = id;
            }
            RunEvent::Text(chunk) => said.push_str(&chunk),
            RunEvent::Tool {
                name, done, failed, ..
            } => {
                if !done {
                    tool_calls += 1;
                    let note = std::mem::take(&mut said);
                    if let Some(progress) = &turn.progress {
                        if !note.trim().is_empty() && progress.send(note).is_ok() {
                            delivered += 1;
                        }
                    }
                } else if failed && !refused.contains(&name) {
                    refused.push(name);
                }
            }
            RunEvent::NeedsAnswer { request_id, prompt } => {
                // Nobody here may approve or answer: the turn ends and names what it asked.
                interrupt(core, &thread).await;
                let offer = crate::spend_guard::observe_question(
                    &core.pool,
                    &plan.harness,
                    &request_id,
                    &prompt,
                );
                match offer.await {
                    Ok(None) => {}
                    Ok(Some(refusal)) => {
                        offered = Some(refusal);
                        break Some(("failed", refusal.message().to_owned()));
                    }
                    Err(error) => break Some(("failed", error.to_string())),
                }
                refused.push(core_agent::question_text(&prompt));
                response = std::mem::take(&mut said);
                break None;
            }
            RunEvent::Usage { tokens } => {
                log.used(tokens);
                if let Err(error) =
                    super::usage_limits::record_usage(&core.pool, &request.run_id, tokens).await
                {
                    tracing::warn!(%error, "the restricted turn's usage was not recorded");
                }
            }
            RunEvent::Ended(RunEnd::Succeeded { response: all }) => {
                response = if said.trim().is_empty() && delivered == 0 {
                    all
                } else {
                    std::mem::take(&mut said)
                };
                break None;
            }
            RunEvent::Ended(RunEnd::Failed { code, message }) => {
                core.observe_failed(&plan.harness, &message).await;
                let error = format!("{code}: {message}");
                break Some((
                    if code == TURN_TIMED_OUT {
                        "timeout"
                    } else {
                        "failed"
                    },
                    if code == "HARNESS_STREAM_ENDED" {
                        format!("{TRANSPORT_LOST_MID_TURN}: {error}")
                    } else if tool_calls == 0 {
                        format!("{PROVIDER_FAILURE_BEFORE_EFFECTS} {error}")
                    } else {
                        error
                    },
                ));
            }
            RunEvent::Ended(RunEnd::Stopped) => break Some(("cancelled", STOPPED.to_owned())),
        }
    };
    log.end(failure.as_ref().map_or("ok", |(outcome, _)| outcome))
        .await;
    if !thread.is_empty() && !resumable {
        if let Err(error) = host.close(&thread).await {
            tracing::warn!(%error, thread, "a finished restricted thread was not closed");
        }
    }
    if let Some((outcome, error)) = failure {
        if let Some(refusal) = offered {
            return held(core, plan, &turn, refusal.message().to_owned()).await;
        }
        // A failure that left the harness held is the owner's to read, not the guest's.
        if outcome == "failed" {
            if let Err(why) = core.guarded(&plan.harness).await? {
                return held(core, plan, &turn, why).await;
            }
        }
        return Err(HubError::message(error));
    }
    if !refused.is_empty() {
        response = with_refusals(&response, &refused, turn.language);
    }
    Ok(TurnOutcome {
        thread_id: if resumable { thread } else { String::new() },
        resumed,
        turn_id: String::new(),
        text: response,
        approvals_allowed: 0,
        approvals_denied: u32::try_from(refused.len()).unwrap_or(u32::MAX),
        messages_delivered: delivered,
        tool_calls,
    })
}

/// A turn that may not run. A job's error carries the reason for the scheduler to report; a guest
/// only learns that the bot cannot answer now, and the owner is told why.
async fn held(
    core: &AgentCore,
    plan: &Plan,
    turn: &RestrictedTurn,
    why: String,
) -> Result<TurnOutcome> {
    if plan.who == Unattendee::Job {
        return Err(HubError::message(format!("{JOB_HELD}{why}")));
    }
    crate::spend_guard::tell_held(&core.pool, &plan.harness, None, &why).await?;
    let text = match turn.language {
        OwnerLanguage::Korean => "지금은 답변할 수 없어요.",
        OwnerLanguage::English => "I cannot answer right now.",
    };
    Ok(TurnOutcome {
        thread_id: turn.thread.clone().unwrap_or_default(),
        resumed: turn.thread.is_some(),
        turn_id: HELD_TURN.to_owned(),
        text: text.to_owned(),
        approvals_allowed: 0,
        approvals_denied: 0,
        messages_delivered: 0,
        tool_calls: 0,
    })
}

async fn interrupt(core: &AgentCore, thread: &str) {
    if let Err(error) = core.host().stop(thread).await {
        tracing::warn!(%error, thread, "a restricted turn was not stopped");
    }
}

fn with_refusals(reply: &str, refused: &[String], language: OwnerLanguage) -> String {
    let names = refused.join(", ");
    let line = match language {
        OwnerLanguage::Korean => {
            format!("실행하지 않음(거절되었거나 실패): {names}. 오너가 직접 요청해야 해요.")
        }
        OwnerLanguage::English => {
            format!("Not done (refused or failed): {names}. The owner has to ask for it himself.")
        }
    };
    if reply.trim().is_empty() || crate::chat::reply::is_explicit_silence(reply) {
        line
    } else {
        format!("{}\n\n{line}", reply.trim_end())
    }
}

/// The owner's full-access setting (`OMON_FULL_ACCESS`, on unless switched off).
fn full_access() -> bool {
    crate::hub_env::var("OMON_FULL_ACCESS").map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

pub fn cron_total_timeout(value: Option<&str>) -> Duration {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => CRON_TURN_TOTAL_TIMEOUT,
        Some(value) => match value.parse::<u64>().ok().filter(|secs| *secs > 0) {
            Some(secs) => Duration::from_secs(secs),
            None => {
                tracing::warn!(
                    value,
                    "invalid OMON_OMO_CRON_TURN_TOTAL_TIMEOUT_SECS, expected a positive integer"
                );
                CRON_TURN_TOTAL_TIMEOUT
            }
        },
    }
}

/// The model of scheduled agent jobs: one restricted turn per run on this machine's core.
pub struct JobModel;

const NO_CORE: &str = "the supervisor core has not started on this computer";

#[async_trait]
impl crate::lanes::kibitzer::ModelTurn for JobModel {
    async fn complete(&self, prompt: &str) -> Result<String> {
        self.complete_with(prompt, None, &[]).await
    }

    async fn held(&self) -> Result<Option<String>> {
        let Some(core) = core_agent::for_jobs() else {
            return Ok(Some(NO_CORE.to_owned()));
        };
        let harness = core.settings().await?.core.harness;
        Ok(core.guarded(&harness).await?.err())
    }

    async fn complete_with(
        &self,
        prompt: &str,
        model: Option<&str>,
        toolsets: &[String],
    ) -> Result<String> {
        let core = core_agent::for_jobs()
            .ok_or_else(|| HubError::message(format!("{JOB_HELD}{NO_CORE}")))?;
        run_job(&core, prompt, model, toolsets).await
    }
}

/// One scheduled turn on `core`.
pub async fn run_job(
    core: &AgentCore,
    prompt: &str,
    model: Option<&str>,
    toolsets: &[String],
) -> Result<String> {
    let plan = plan(core, Unattendee::Job, toolsets)
        .await
        .map_err(|error| HubError::message(format!("{JOB_REFUSED}{error}")))?;
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    let language = OwnerLanguage::detect(prompt);
    let timeout = cron_total_timeout(
        crate::hub_env::var("OMON_OMO_CRON_TURN_TOTAL_TIMEOUT_SECS")
            .ok()
            .as_deref(),
    );
    let outcome = run(
        core,
        &plan,
        RestrictedTurn {
            instructions: None,
            prompt: prompt.to_owned(),
            cwd,
            thread: None,
            model: model.map(str::to_owned),
            deadline: timeout,
            language,
            progress: None,
            session: None,
        },
    )
    .await?;
    if !outcome.thread_id.is_empty() {
        if let Err(error) = core.host().close(&outcome.thread_id).await {
            tracing::warn!(%error, "a finished job thread was not closed");
        }
    }
    let mut text = outcome.text;
    let silent = text.trim().is_empty()
        || crate::cron::is_cron_silence_response(text.trim())
        || !crate::cron::parse_wake_gate(text.trim());
    if full_access() && !silent {
        let note = match language {
            OwnerLanguage::Korean => {
                format!("(전체 권한 대신 {} 권한으로 실행했어요.)", plan.preset)
            }
            OwnerLanguage::English => {
                format!("(Ran with {} permissions, not full access.)", plan.preset)
            }
        };
        text = format!("{}\n\n{note}", text.trim_end());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::super::fake_core_host::{core, core_on};
    use super::*;

    fn turn(prompt: &str) -> RestrictedTurn {
        RestrictedTurn {
            instructions: None,
            prompt: prompt.to_owned(),
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            thread: None,
            model: None,
            deadline: Duration::from_secs(30),
            language: OwnerLanguage::English,
            progress: None,
            session: None,
        }
    }

    #[tokio::test]
    async fn a_guest_gets_no_tools_of_the_owner_and_no_memory() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) = core_on(&pool, "omo-compatible").await;
        let plan = plan(&core, Unattendee::Guest, &[]).await.unwrap();
        run(&core, &plan, turn("hello")).await.unwrap();
        let runs = host.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].servers, 0);
        assert!(runs[0].request.env.is_empty());
        assert_eq!(runs[0].request.permission.as_deref(), Some("read-only"));
        // Exactly what was asked: no role, task records or owner memory around it.
        assert_eq!(runs[0].request.prompt, "hello");
        assert!(runs[0].args.is_empty());
    }

    #[tokio::test]
    async fn a_declined_call_is_reported() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, _host, _data) = core_on(&pool, "omo-compatible").await;
        let plan = plan(&core, Unattendee::Guest, &[]).await.unwrap();
        let outcome = run(&core, &plan, turn("DECLINE_ME")).await.unwrap();
        assert_eq!(outcome.approvals_denied, 1);
        assert!(outcome.text.contains("bash"));
    }

    #[tokio::test]
    async fn an_unproven_harness_is_refused_before_anything_runs() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) = core(&pool).await;
        assert!(plan(&core, Unattendee::Guest, &[]).await.is_err());
        let error = run_job(&core, "do it", None, &[]).await.unwrap_err();
        assert!(error.to_string().starts_with(JOB_REFUSED));
        assert!(host.runs().is_empty());
    }

    #[tokio::test]
    async fn a_guest_over_the_limit_is_not_run_and_only_the_owner_learns_why() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) = core_on(&pool, "omo-compatible").await;
        crate::supervisor::usage_limits::use_up_today(&pool).await;
        let plan = plan(&core, Unattendee::Guest, &[]).await.unwrap();
        let outcome = run(&core, &plan, turn("hello")).await.unwrap();
        assert!(host.runs().is_empty());
        assert_eq!(outcome.turn_id, HELD_TURN);
        assert_eq!(outcome.text, "I cannot answer right now.");
        let notice: String =
            sqlx::query_scalar("SELECT value FROM hub_meta WHERE key LIKE 'spend_notice:held:%'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(notice.contains("usage limit"), "{notice}");
    }

    #[tokio::test]
    async fn a_job_over_the_limit_is_not_run_and_is_reported_once() {
        let pool = crate::storage::memory().await.unwrap();
        let (core, host, _data) = core_on(&pool, "omo-compatible").await;
        crate::supervisor::usage_limits::use_up_today(&pool).await;
        let error = run_job(&core, "do it", None, &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(host.runs().is_empty());
        assert!(
            error.starts_with(JOB_HELD) && error.contains("usage limit"),
            "{error}"
        );
        for _ in 0..2 {
            crate::spend_guard::tell_job_held(&pool, "digest", &error)
                .await
                .unwrap();
        }
        let notices: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM hub_meta WHERE key LIKE 'spend_notice:held-job:digest:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(notices, 1);
    }

    #[test]
    fn the_cron_turn_ceiling_follows_omo() {
        assert_eq!(cron_total_timeout(None), CRON_TURN_TOTAL_TIMEOUT);
        assert_eq!(cron_total_timeout(Some(" ")), CRON_TURN_TOTAL_TIMEOUT);
        assert_eq!(cron_total_timeout(Some("120")), Duration::from_secs(120));
        assert_eq!(cron_total_timeout(Some("0")), CRON_TURN_TOTAL_TIMEOUT);
        assert_eq!(cron_total_timeout(Some("later")), CRON_TURN_TOTAL_TIMEOUT);
    }
}
