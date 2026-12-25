//! A chat turn of the supervisor profile: it runs on the configured core, whatever harness that is.
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{mpsc, watch};

use super::{
    record_tool_call_event, wait_generation_cancel, CliExecutionOutcome, HarnessStreamEvent,
    HarnessTurnRequest,
};
use crate::error::{HubError, Result};
use crate::meta::mhc_profile::ConversationScope;
use crate::supervisor::app_work::{AppTurnGuard, OwnerChannel};
use crate::supervisor::core_agent::{self, SupervisorCore, TurnRequest, CORE_STOPPED};
use crate::supervisor::orchestration::RunEvent;
use crate::supervisor_chat::cancel::TurnCancelHandle;
use crate::supervisor_chat::ops::SupervisorToolCall;

/// Room for events the chat has not taken yet; a full channel slows the run down.
const EVENT_BUFFER: usize = 64;

/// The text and tool calls seen so far, in the chat's event form.
struct Forward {
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    text: String,
    tools: Mutex<Vec<SupervisorToolCall>>,
}

impl Forward {
    fn take(&mut self, event: RunEvent) {
        let mapped = match event {
            RunEvent::Text(delta) => {
                self.text.push_str(&delta);
                HarnessStreamEvent::TextDelta(delta)
            }
            RunEvent::Tool {
                id,
                name,
                done: false,
                ..
            } => HarnessStreamEvent::ToolStart {
                call_id: id,
                name,
                summary: None,
            },
            RunEvent::Tool {
                id,
                name,
                done: true,
                failed,
            } => HarnessStreamEvent::ToolEnd {
                call_id: id,
                name,
                ok: !failed,
                summary: None,
            },
            RunEvent::Started { .. }
            | RunEvent::NeedsAnswer { .. }
            | RunEvent::Usage { .. }
            | RunEvent::Ended(_) => return,
        };
        record_tool_call_event(&self.tools, &mapped);
        (self.on_event)(mapped);
    }

    fn tool_calls(&self) -> Vec<SupervisorToolCall> {
        self.tools
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) async fn execute(
    req: &HarnessTurnRequest,
    model: Option<String>,
    images: &[PathBuf],
    cancel: TurnCancelHandle,
    mut generation_cancel: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
) -> Result<CliExecutionOutcome> {
    let core = core_agent::installed().ok_or_else(|| HubError::Agent {
        code: CORE_STOPPED,
        message: "the supervisor core has not started on this computer".to_owned(),
    })?;
    let channel_key = format!("chat:{}", req.thread_id);
    let scope = ConversationScope {
        project_id: None,
        channel_key: channel_key.clone(),
    };
    let runtime = core.runtime();
    let guard = AppTurnGuard::begin_on(
        runtime.turns(),
        OwnerChannel {
            channel_key: std::borrow::Cow::Owned(channel_key),
            adapter: crate::supervisor::ChannelProvider::Desktop,
            owner_authored: !req.tainted,
        },
        req.request_id.as_deref().unwrap_or(&req.turn_id),
        &req.prompt,
    );
    let message = match req.system_context.as_deref() {
        Some(context) if !context.trim().is_empty() => format!("{context}\n\n{}", req.prompt),
        _ => req.prompt.clone(),
    };
    let (events, mut received) = mpsc::channel(EVENT_BUFFER);
    let mut request = TurnRequest::new(message);
    request.request_id = req.request_id.clone();
    request.model = model;
    request.cwd = req.workspace_path.clone();
    request.deadline = req.timeout;
    request.image_paths = images
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    request.events = Some(events);
    let mut forward = Forward {
        on_event,
        text: String::new(),
        tools: Mutex::default(),
    };
    let turn = core.turn(&scope, guard.token(), request);
    tokio::pin!(turn);
    let stopped = async {
        tokio::select! {
            () = cancel.cancelled() => {}
            () = wait_generation_cancel(&mut generation_cancel) => {}
        }
    };
    tokio::pin!(stopped);
    let mut cancelled = false;
    let reply = loop {
        tokio::select! {
            reply = &mut turn => break Some(reply),
            Some(event) = received.recv() => forward.take(event),
            () = &mut stopped, if !cancelled => {
                cancelled = true;
                if let Err(error) = core.stop(&scope).await {
                    // No run has started yet: dropping the turn is all there is to stop.
                    tracing::debug!(%error, "the cancelled turn had no running core thread");
                    break None;
                }
            }
        }
    };
    drop(guard);
    while let Ok(event) = received.try_recv() {
        forward.take(event);
    }
    let tool_calls = forward.tool_calls();
    match reply {
        Some(Ok(reply)) if !cancelled => Ok(CliExecutionOutcome::Completed {
            reply: reply.shown(),
            exit_code: 0,
            tool_calls,
        }),
        Some(Err(error)) if !cancelled => Err(error),
        _ => Ok(CliExecutionOutcome::Cancelled {
            partial_reply: forward.text,
            tool_calls,
        }),
    }
}
