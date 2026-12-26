//! A chat turn of the supervisor profile: it runs on the configured core, whatever harness that is.
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{mpsc, watch};

use super::{
    core_stopped, paragraph_gap, prompt_with_context, record_tool_call_event, unattended_preset,
    wait_generation_cancel, CliExecutionOutcome, HarnessKind, HarnessStreamEvent,
    HarnessTurnRequest, PermissionMode, Unattendee,
};
use crate::chat::owner_turn::{self, Place};
use crate::chat::session::SessionKey;
use crate::error::{HubError, Result};
use crate::supervisor::app_work::{AppTurnGuard, OwnerChannel};
use crate::supervisor::core_agent::{self, SupervisorCore, TurnRequest};
use crate::supervisor::orchestration::RunEvent;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor_chat::cancel::TurnCancelHandle;
use crate::supervisor_chat::ops::SupervisorToolCall;

/// Room for events the chat has not taken yet; a full channel slows the run down.
const EVENT_BUFFER: usize = 64;

/// The text and tool calls seen so far, in the chat's event form.
pub(super) struct Forward {
    pub(super) on_event: Arc<dyn Fn(HarnessStreamEvent) + Send + Sync>,
    pub(super) text: String,
    /// A tool ran since the last text: the next text starts a new paragraph.
    pub(super) block_ended: bool,
    pub(super) tools: Mutex<Vec<SupervisorToolCall>>,
}

impl Forward {
    pub(super) fn take(&mut self, event: RunEvent) {
        let mapped = match event {
            RunEvent::Text(delta) => {
                let gap = if std::mem::take(&mut self.block_ended) {
                    paragraph_gap(&self.text)
                } else {
                    ""
                };
                let delta = format!("{gap}{delta}");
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
        self.block_ended |= matches!(mapped, HarnessStreamEvent::ToolStart { .. });
        record_tool_call_event(&self.tools, &mapped);
        (self.on_event)(mapped);
    }

    pub(super) fn tool_calls(&self) -> Vec<SupervisorToolCall> {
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
    let core = core_agent::installed().ok_or_else(core_stopped)?;
    let channel_key = format!("chat:{}", req.thread_id);
    let scope = ConversationScope {
        project_id: None,
        channel_key: channel_key.clone(),
    };
    let runtime = core.runtime();
    let pool = core.pool();
    let owner = owner_turn::owner_principal(pool).await;
    let place = owner.as_deref().map(|owner| Place {
        owner,
        adapter: crate::supervisor::ChannelProvider::DESKTOP,
        conversation_id: &channel_key,
        channel_id: &req.thread_id,
        thread_id: "",
        reply_thread: None,
    });
    // Every chat is its own channel, so the owner's words there answer what it last asked.
    let (question, answer) = match &place {
        Some(place) if !req.tainted => {
            let chat = SessionKey::new("app", None::<String>, &req.thread_id, None::<String>, "");
            owner_turn::take_answer(pool, place, &chat, &req.prompt, None, Some("")).await
        }
        _ => (None, None),
    };
    let guard = AppTurnGuard::begin_bound_for_question(
        runtime.turns(),
        OwnerChannel {
            channel_key: std::borrow::Cow::Owned(channel_key.clone()),
            adapter: crate::supervisor::ChannelProvider::DESKTOP,
            owner_authored: !req.tainted,
        },
        req.request_id.as_deref().unwrap_or(&req.turn_id),
        &req.prompt,
        None,
        question,
    );
    let said = answer.as_deref().unwrap_or(&req.prompt);
    let message = prompt_with_context(req.system_context.as_deref(), said);
    let (events, mut received) = mpsc::channel(EVENT_BUFFER);
    let mut request = TurnRequest::new(message);
    request.request_id = req.request_id.clone();
    request.model = model;
    request.vault_access = !req.tainted;
    if req.tainted {
        let harness = core.settings().await?.core.harness;
        let preset = unattended_preset(&harness, Unattendee::Guest).map_err(HubError::message)?;
        request.permission = Some(preset.to_owned());
    } else if let Some(mode) = req
        .permission_override
        .filter(|mode| *mode != PermissionMode::Supervised)
    {
        // The core's own limits are the supervised mode; the owner chose another for this chat.
        let harness = HarnessKind::parse(&core.settings().await?.core.harness)?;
        request.permission = harness.preset(mode);
    }
    request.cwd = req.workspace_path.clone();
    request.effort = req.effort_override.clone();
    request.deadline = req.timeout;
    request.image_paths = images
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    request.events = Some(events);
    let mut forward = Forward {
        on_event,
        text: String::new(),
        block_ended: false,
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
    let record = guard.record();
    drop(guard);
    while let Ok(event) = received.try_recv() {
        forward.take(event);
    }
    let tool_calls = forward.tool_calls();
    match reply {
        Some(Ok(reply)) if !cancelled => {
            let reply = match &place {
                Some(place) => owner_turn::conclude(pool, place, reply, record, |text| text)
                    .await
                    .map_err(HubError::message)?
                    .stored(),
                None => reply.shown(),
            };
            Ok(CliExecutionOutcome::Completed {
                reply,
                exit_code: 0,
                tool_calls,
            })
        }
        Some(Err(error)) if !cancelled => {
            let started = match &place {
                Some(place) => {
                    owner_turn::started_anyway(pool, place, &error.to_string(), &record).await
                }
                None => None,
            };
            match started {
                Some(reply) => Ok(CliExecutionOutcome::Completed {
                    reply,
                    exit_code: 0,
                    tool_calls,
                }),
                None => Err(error),
            }
        }
        _ => Ok(CliExecutionOutcome::Cancelled {
            partial_reply: forward.text,
            tool_calls,
        }),
    }
}
