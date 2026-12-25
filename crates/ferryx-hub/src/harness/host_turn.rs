//! A chat turn of a profile on a registered harness: one new thread per turn, closed when the
//! turn ends. The conversation so far arrives in the request's system context.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::core_turn::Forward;
use super::{
    byok_secret, core_stopped, wait_generation_cancel, CliExecutionOutcome, HarnessKind,
    HarnessStreamEvent, HarnessTurnRequest, PermissionMode,
};
use crate::error::{HubError, Result};
use crate::supervisor::core_agent::{question_text, AgentCore, CallLog, CoreChoice};
use crate::supervisor::fap_host::CoreHost;
use crate::supervisor::orchestration::{RunEnd, RunEvent, RunRequest};
use crate::supervisor_chat::cancel::TurnCancelHandle;

/// How long a thread waiting for the owner's answer is kept.
pub(super) const ANSWER_IDLE: Duration = Duration::from_secs(30 * 60);

/// A thread that asked a question, with the stream its turn goes on in once answered.
struct Parked {
    id: String,
    thread: String,
    request_id: String,
    prompt: Value,
    events: mpsc::Receiver<RunEvent>,
    /// The run goes on once answered: its usage and its one model-call record.
    run_id: String,
    log: CallLog,
}

/// Parked threads by chat thread and harness.
static PARKED: crate::running_bot::BotSlot<HashMap<String, Parked>> =
    crate::running_bot::BotSlot::new();

async fn close(host: &dyn CoreHost, thread: &str) {
    if let Err(error) = host.close(thread).await {
        tracing::warn!(%error, thread, "a chat turn's thread was not closed");
    }
}

/// Keeps `parked` for the next message, and closes it if none comes within `idle`.
fn park(host: Arc<dyn CoreHost>, key: String, parked: Parked, idle: Duration) {
    let id = parked.id.clone();
    PARKED.with(|map| map.insert(key.clone(), parked));
    crate::running_bot::spawn(async move {
        tokio::time::sleep(idle).await;
        let expired = PARKED.with(|map| {
            map.get(&key)
                .is_some_and(|parked| parked.id == id)
                .then(|| map.remove(&key))
                .flatten()
        });
        if let Some(parked) = expired {
            close(host.as_ref(), &parked.thread).await;
        }
    });
}

/// The owner's message as the answer: the option it names, else its text.
fn answer(prompt: &Value, message: &str) -> Value {
    let said = message.trim();
    let option = prompt["options"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| {
            ["label", "name", "optionId", "id"]
                .iter()
                .filter_map(|key| option[*key].as_str())
                .chain(option.as_str())
                .any(|name| name.eq_ignore_ascii_case(said))
        });
    match option.and_then(|option| {
        option["optionId"]
            .as_str()
            .or_else(|| option["id"].as_str())
            .or_else(|| option.as_str())
    }) {
        Some(id) => json!({ "optionId": id }),
        None => json!(said),
    }
}

pub(super) struct HostTurn<'a> {
    /// Guards the run and records it.
    pub core: &'a AgentCore,
    pub host: Arc<dyn CoreHost>,
    /// The folder of a turn with no workspace.
    pub cwd: &'a str,
    pub idle: Duration,
    pub kind: &'a HarnessKind,
    pub req: &'a HarnessTurnRequest,
    pub model: Option<String>,
    pub permission: PermissionMode,
    pub byok_env_var: Option<&'a str>,
    pub images: &'a [PathBuf],
}

/// Refuses images for a profile whose harness does not take them.
pub(super) async fn check_images(
    host: Option<Arc<dyn CoreHost>>,
    kind: &HarnessKind,
) -> Result<()> {
    // The core answers for what its own harness takes.
    if kind.is_core() {
        return Ok(());
    }
    if let HarnessKind::Registered(id) = kind {
        let listed = host.ok_or_else(core_stopped)?.listing().await?;
        if listed.iter().any(|info| info.id == *id && info.images) {
            return Ok(());
        }
    }
    Err(HubError::message(format!(
        "a {} harness does not accept images",
        kind.as_str()
    )))
}

/// The provider key of this bot. A key the daemon holds for another bot is blanked, never handed on.
fn key_env(name: Option<&str>) -> Vec<(String, String)> {
    let Some(name) = name else {
        return Vec::new();
    };
    match byok_secret(name) {
        Some(secret) => vec![(name.to_owned(), secret)],
        None if std::env::var_os(name).is_some() => vec![(name.to_owned(), String::new())],
        None => Vec::new(),
    }
}

/// The reply of a turn that was not run: the owner is the one reading it.
fn held_reply(why: &str) -> CliExecutionOutcome {
    CliExecutionOutcome::Completed {
        reply: crate::locale::text(
            &format!("실행을 시작하지 않았습니다: {why}"),
            &format!("The run did not start: {why}"),
        ),
        exit_code: 0,
        tool_calls: Vec::new(),
    }
}

pub(super) async fn execute(
    turn: HostTurn<'_>,
    cancel: TurnCancelHandle,
    mut generation_cancel: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
) -> Result<CliExecutionOutcome> {
    let host = turn.host.clone();
    let req = turn.req;
    let harness = turn.kind.as_str();
    let key = format!("{}\n{harness}", req.thread_id);
    let waiting = PARKED.with(|map| map.contains_key(&key));
    if waiting && !turn.images.is_empty() {
        return Err(HubError::message(
            "an answer to a question cannot carry images",
        ));
    }
    let pinned = match turn.core.guarded(harness).await? {
        Ok(model) => model,
        Err(why) => {
            if let Some(parked) = PARKED.with(|map| map.remove(&key)) {
                close(host.as_ref(), &parked.thread).await;
            }
            return Ok(held_reply(&why));
        }
    };
    let deadline = tokio::time::Instant::now() + req.timeout;
    let (mut events, mut thread, run_id, mut log) = match PARKED.with(|map| map.remove(&key)) {
        Some(parked) => {
            let said = answer(&parked.prompt, &req.prompt);
            if let Err(error) = host.answer(&parked.thread, &parked.request_id, said).await {
                close(host.as_ref(), &parked.thread).await;
                parked.log.end("failed").await;
                return Err(error);
            }
            (
                parked.events,
                Some(parked.thread),
                parked.run_id,
                parked.log,
            )
        }
        None => {
            let model = match pinned.or(turn.model) {
                Some(model) => Some(model),
                None => host.default_model(harness).await,
            };
            let prompt = match req.system_context.as_deref() {
                Some(context) if !context.trim().is_empty() => {
                    format!("{context}\n\n{}", req.prompt)
                }
                _ => req.prompt.clone(),
            };
            let mut log = turn.core.call_log(
                crate::usage::current_role().unwrap_or("conversation"),
                &prompt,
            );
            log.ran_on(&CoreChoice {
                harness: harness.to_owned(),
                model: model.clone(),
            });
            let started = host
                .run(RunRequest {
                    run_id: req.turn_id.clone(),
                    harness_id: harness.to_owned(),
                    model,
                    cwd: req
                        .workspace_path
                        .clone()
                        .unwrap_or_else(|| turn.cwd.to_owned()),
                    prompt,
                    thread: None,
                    image_paths: turn
                        .images
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect(),
                    env: key_env(turn.byok_env_var),
                    permission: turn.kind.preset(turn.permission),
                    effort: req.effort_override.clone(),
                })
                .await;
            match started {
                Ok(events) => (events, None, req.turn_id.clone(), log),
                Err(error) => {
                    log.end("failed").await;
                    turn.core.observe_failed(harness, &error.to_string()).await;
                    return match turn.core.guarded(harness).await? {
                        Err(why) => Ok(held_reply(&why)),
                        Ok(_) => Err(error),
                    };
                }
            }
        }
    };
    let mut forward = Forward {
        on_event,
        text: String::new(),
        tools: Mutex::default(),
    };
    let stopped = async {
        tokio::select! {
            () = cancel.cancelled() => {}
            () = wait_generation_cancel(&mut generation_cancel) => {}
        }
    };
    tokio::pin!(stopped);
    // The thread id is the first event, so a stopped turn always has a thread to close.
    if thread.is_none() {
        thread = match events.recv().await {
            Some(RunEvent::Started { thread }) => Some(thread),
            _ => None,
        };
    }
    let Some(thread) = thread else {
        log.end("failed").await;
        return Err(HubError::message(format!(
            "harness '{harness}' did not start a thread"
        )));
    };
    let mut asked = None;
    let mut timed_out = false;
    // `None` once the owner or the hub stopped the turn.
    let outcome: Option<Result<String>> = loop {
        let event = tokio::select! {
            () = &mut stopped => break None,
            () = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                break Some(Err(HubError::message(format!(
                    "harness '{harness}' timed out after {}s",
                    req.timeout.as_secs()
                ))));
            }
            event = events.recv() => event,
        };
        match event {
            Some(RunEvent::Ended(end)) => {
                break match end {
                    RunEnd::Succeeded { response } => Some(Ok(response)),
                    RunEnd::Stopped => None,
                    RunEnd::Failed { code, message } => {
                        turn.core.observe_failed(harness, &message).await;
                        Some(Err(HubError::message(format!(
                            "harness '{harness}' failed ({code}): {message}"
                        ))))
                    }
                };
            }
            Some(RunEvent::NeedsAnswer { request_id, prompt }) => {
                // A spend offer is never put to the owner.
                match crate::spend_guard::observe_question(
                    turn.core.pool(),
                    harness,
                    &request_id,
                    &prompt,
                )
                .await
                {
                    Ok(None) => {}
                    Ok(Some(refusal)) => {
                        break Some(Err(HubError::message(refusal.message())));
                    }
                    Err(error) => break Some(Err(error)),
                }
                let text = question_text(&prompt);
                asked = Some((request_id, prompt));
                break Some(Ok(text));
            }
            Some(RunEvent::Usage { tokens }) => {
                log.used(tokens);
                let recorded = crate::supervisor::usage_limits::record_usage(
                    turn.core.pool(),
                    &run_id,
                    tokens,
                );
                if let Err(error) = recorded.await {
                    tracing::warn!(%error, "the chat turn's usage was not recorded");
                }
            }
            Some(event) => forward.take(event),
            None => {
                break Some(Err(HubError::message(format!(
                    "harness '{harness}' ended without a result"
                ))));
            }
        }
    };
    match asked {
        Some((request_id, prompt)) => {
            let parked = Parked {
                id: req.turn_id.clone(),
                thread,
                request_id,
                prompt,
                events,
                run_id,
                log,
            };
            park(host, key, parked, turn.idle);
        }
        None => {
            log.end(match &outcome {
                Some(Ok(_)) => "ok",
                Some(Err(_)) if timed_out => "timeout",
                Some(Err(_)) => "failed",
                None => "cancelled",
            })
            .await;
            // Closing also stops a turn that is still running.
            close(host.as_ref(), &thread).await;
        }
    }
    let tool_calls = forward.tool_calls();
    match outcome {
        Some(Ok(reply)) => Ok(CliExecutionOutcome::Completed {
            reply,
            exit_code: 0,
            tool_calls,
        }),
        Some(Err(error)) => Err(error),
        None => Ok(CliExecutionOutcome::Cancelled {
            partial_reply: forward.text,
            tool_calls,
        }),
    }
}

#[cfg(test)]
#[path = "host_turn/tests.rs"]
mod tests;
