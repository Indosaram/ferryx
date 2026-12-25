//! A chat turn of a profile on a registered harness: one new thread per turn, closed when the
//! turn ends. The conversation so far arrives in the request's system context.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use super::core_turn::Forward;
use super::{
    byok_secret, core_stopped, wait_generation_cancel, CliExecutionOutcome, HarnessKind,
    HarnessStreamEvent, HarnessTurnRequest, PermissionMode,
};
use crate::error::{HubError, Result};
use crate::supervisor::core_agent;
use crate::supervisor::orchestration::{RunEnd, RunEvent, RunRequest};
use crate::supervisor_chat::cancel::TurnCancelHandle;

/// The error code of a turn whose harness stopped to ask something a chat turn cannot answer.
const NEEDS_ANSWER: &str = "HARNESS_NEEDS_ANSWER";

pub(super) struct HostTurn<'a> {
    pub kind: &'a HarnessKind,
    pub req: &'a HarnessTurnRequest,
    pub model: Option<String>,
    pub permission: PermissionMode,
    pub byok_env_var: Option<&'a str>,
    pub images: &'a [PathBuf],
}

/// Refuses images for a profile whose harness does not take them.
pub(super) async fn check_images(kind: &HarnessKind) -> Result<()> {
    // The core answers for what its own harness takes.
    if kind.is_core() {
        return Ok(());
    }
    if let HarnessKind::Registered(id) = kind {
        let core = core_agent::installed().ok_or_else(core_stopped)?;
        let listed = core.host().listing().await?;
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

pub(super) async fn execute(
    turn: HostTurn<'_>,
    cancel: TurnCancelHandle,
    mut generation_cancel: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
) -> Result<CliExecutionOutcome> {
    let core = core_agent::installed().ok_or_else(core_stopped)?;
    let host = core.host();
    let req = turn.req;
    let harness = turn.kind.as_str();
    let model = match turn.model {
        Some(model) => Some(model),
        None => host.default_model(harness).await,
    };
    let prompt = match req.system_context.as_deref() {
        Some(context) if !context.trim().is_empty() => format!("{context}\n\n{}", req.prompt),
        _ => req.prompt.clone(),
    };
    let deadline = tokio::time::Instant::now() + req.timeout;
    let mut events = host
        .run(RunRequest {
            run_id: req.turn_id.clone(),
            harness_id: harness.to_owned(),
            model,
            cwd: req
                .workspace_path
                .clone()
                .unwrap_or_else(|| core.cwd().to_owned()),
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
        .await?;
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
    let thread = match events.recv().await {
        Some(RunEvent::Started { thread }) => thread,
        _ => {
            return Err(HubError::message(format!(
                "harness '{harness}' did not start a thread"
            )));
        }
    };
    // `None` once the owner or the hub stopped the turn.
    let outcome: Option<Result<String>> = loop {
        let event = tokio::select! {
            () = &mut stopped => break None,
            () = tokio::time::sleep_until(deadline) => {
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
                    RunEnd::Failed { code, message } => Some(Err(HubError::message(format!(
                        "harness '{harness}' failed ({code}): {message}"
                    )))),
                };
            }
            Some(RunEvent::NeedsAnswer { prompt, .. }) => {
                break Some(Err(HubError::Agent {
                    code: NEEDS_ANSWER,
                    message: format!("harness '{harness}' asked for an answer: {prompt}"),
                }));
            }
            Some(event) => forward.take(event),
            None => {
                break Some(Err(HubError::message(format!(
                    "harness '{harness}' ended without a result"
                ))));
            }
        }
    };
    // Closing also stops a turn that is still running.
    if let Err(error) = host.close(&thread).await {
        tracing::warn!(%error, thread, "a chat turn's thread was not closed");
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
