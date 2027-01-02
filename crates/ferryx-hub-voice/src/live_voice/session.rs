//! Unified full-duplex live voice session channel and tool executor abstraction.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::tools::{parse_tool_call, tool_status_summary, LiveVoiceToolCall};
use super::types::{
    LiveVoiceClientEvent, LiveVoicePendingDecision, LiveVoiceProvider, LiveVoiceServerEvent,
    LiveVoiceSessionSummary, LiveVoiceState,
};
use super::LiveVoiceCredentials;

/// Result of answering a pending decision through [`LiveVoiceToolExecutor::answer_decision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveVoiceDecisionAnswerResult {
    pub session_ref: String,
    pub prompt_id: String,
    pub option_index: usize,
    pub summary: String,
}

/// Host-side execution bridge invoked when the live voice model calls a tool.
#[async_trait]
pub trait LiveVoiceToolExecutor: Send + Sync {
    async fn ask_supervisor(&self, text: String, mentions: Vec<String>) -> Result<String, String>;

    async fn list_pending_decisions(&self) -> Result<Vec<LiveVoicePendingDecision>, String>;

    async fn answer_decision(
        &self,
        session_ref: String,
        prompt_id: String,
        option_index: usize,
    ) -> Result<LiveVoiceDecisionAnswerResult, String>;

    async fn list_sessions(&self) -> Result<Vec<LiveVoiceSessionSummary>, String> {
        Ok(Vec::new())
    }

    async fn send_message_to_session(
        &self,
        _session_ref: String,
        _text: String,
    ) -> Result<String, String> {
        Err("Sending messages directly to a session is unavailable on this host.".to_owned())
    }
}

/// Complete configuration required to open one upstream full-duplex live voice session.
#[derive(Debug, Clone)]
pub struct LiveVoiceSessionConfig {
    pub session_id: String,
    pub provider: LiveVoiceProvider,
    pub model: String,
    pub voice: String,
    pub instructions: String,
    pub pending_decision_count: usize,
    pub credentials: LiveVoiceCredentials,
    /// Optional upstream WebSocket URL override for deterministic loopback tests.
    pub ws_url_override: Option<String>,
}

/// Client-to-upstream half of [`LiveVoiceUpstream`].
pub struct LiveVoiceUpstreamSender {
    pub pcm_in_tx: mpsc::Sender<Vec<u8>>,
    pub client_event_tx: mpsc::Sender<LiveVoiceClientEvent>,
}

/// Upstream-to-client half of [`LiveVoiceUpstream`].
pub struct LiveVoiceUpstreamReceiver {
    pub pcm_out_rx: mpsc::Receiver<Vec<u8>>,
    pub server_event_rx: mpsc::Receiver<LiveVoiceServerEvent>,
}

/// Cooperative cancellation + task handle for an active upstream live voice session.
pub struct LiveVoiceCancelHandle {
    cancel_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl LiveVoiceCancelHandle {
    pub fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    pub fn abort(&self) {
        self.cancel();
        self.task.abort();
    }

    pub async fn finish(self) {
        self.cancel();
        let _ = self.task.await;
    }
}

/// Unified channel bridging client WebSocket traffic and the active upstream voice provider.
pub struct LiveVoiceUpstream {
    pub pcm_in_tx: mpsc::Sender<Vec<u8>>,
    pub client_event_tx: mpsc::Sender<LiveVoiceClientEvent>,
    pub pcm_out_rx: mpsc::Receiver<Vec<u8>>,
    pub server_event_rx: mpsc::Receiver<LiveVoiceServerEvent>,
    cancel_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl LiveVoiceUpstream {
    #[cfg(feature = "hub-voice")]
    pub fn new(
        pcm_in_tx: mpsc::Sender<Vec<u8>>,
        client_event_tx: mpsc::Sender<LiveVoiceClientEvent>,
        pcm_out_rx: mpsc::Receiver<Vec<u8>>,
        server_event_rx: mpsc::Receiver<LiveVoiceServerEvent>,
        cancel_tx: watch::Sender<bool>,
        task: JoinHandle<()>,
    ) -> Self {
        Self {
            pcm_in_tx,
            client_event_tx,
            pcm_out_rx,
            server_event_rx,
            cancel_tx,
            task,
        }
    }

    pub fn split(
        self,
    ) -> (
        LiveVoiceUpstreamSender,
        LiveVoiceUpstreamReceiver,
        LiveVoiceCancelHandle,
    ) {
        (
            LiveVoiceUpstreamSender {
                pcm_in_tx: self.pcm_in_tx,
                client_event_tx: self.client_event_tx,
            },
            LiveVoiceUpstreamReceiver {
                pcm_out_rx: self.pcm_out_rx,
                server_event_rx: self.server_event_rx,
            },
            LiveVoiceCancelHandle {
                cancel_tx: self.cancel_tx,
                task: self.task,
            },
        )
    }

    pub fn cancel(&self) {
        let _ = self.cancel_tx.send(true);
    }

    pub async fn shutdown(self) {
        let _ = self.cancel_tx.send(true);
        let _ = self.task.await;
    }
}

/// Executes one parsed tool call against `executor`, emitting status/resolution events to the
/// client. Returns `(tool_response_json, optional_end_call_reason)`.
#[cfg_attr(not(any(feature = "hub-voice", test)), allow(dead_code))]
pub async fn execute_tool_call(
    name: &str,
    raw_args: &Value,
    executor: &Arc<dyn LiveVoiceToolExecutor>,
    server_event_tx: &mpsc::Sender<LiveVoiceServerEvent>,
) -> (Value, Option<String>) {
    let call = match parse_tool_call(name, raw_args) {
        Ok(call) => call,
        Err(error) => {
            return (json!({ "ok": false, "error": error }), None);
        }
    };

    let (status_name, summary) = tool_status_summary(&call);
    let _ = server_event_tx
        .send(LiveVoiceServerEvent::ToolStatus {
            name: status_name,
            summary,
        })
        .await;

    match call {
        LiveVoiceToolCall::AskSupervisor { text, mentions } => {
            let _ = server_event_tx
                .send(LiveVoiceServerEvent::StateChanged {
                    state: LiveVoiceState::Thinking,
                })
                .await;
            match executor.ask_supervisor(text, mentions).await {
                Ok(reply) => (json!({ "ok": true, "reply": reply }), None),
                Err(error) => (json!({ "ok": false, "error": error }), None),
            }
        }
        LiveVoiceToolCall::ListPendingDecisions => match executor.list_pending_decisions().await {
            Ok(decisions) => (
                json!({
                    "ok": true,
                    "count": decisions.len(),
                    "decisions": decisions,
                }),
                None,
            ),
            Err(error) => (json!({ "ok": false, "error": error }), None),
        },
        LiveVoiceToolCall::AnswerDecision {
            session_ref,
            prompt_id,
            option_index,
        } => match executor
            .answer_decision(session_ref.clone(), prompt_id.clone(), option_index)
            .await
        {
            Ok(result) => {
                let _ = server_event_tx
                    .send(LiveVoiceServerEvent::DecisionResolved {
                        session_ref: result.session_ref.clone(),
                        prompt_id: result.prompt_id.clone(),
                        option_index: result.option_index,
                    })
                    .await;
                (
                    json!({
                        "ok": true,
                        "session_ref": result.session_ref,
                        "prompt_id": result.prompt_id,
                        "option_index": result.option_index,
                        "summary": result.summary,
                    }),
                    None,
                )
            }
            Err(error) => (json!({ "ok": false, "error": error }), None),
        },
        LiveVoiceToolCall::ListSessions => match executor.list_sessions().await {
            Ok(sessions) => (
                json!({
                    "ok": true,
                    "count": sessions.len(),
                    "sessions": sessions,
                }),
                None,
            ),
            Err(error) => (json!({ "ok": false, "error": error }), None),
        },
        LiveVoiceToolCall::SendMessageToSession { session_ref, text } => {
            let _ = server_event_tx
                .send(LiveVoiceServerEvent::StateChanged {
                    state: LiveVoiceState::Thinking,
                })
                .await;
            match executor
                .send_message_to_session(session_ref.clone(), text)
                .await
            {
                Ok(summary) => (
                    json!({
                        "ok": true,
                        "session_ref": session_ref,
                        "summary": summary,
                    }),
                    None,
                ),
                Err(error) => (json!({ "ok": false, "error": error }), None),
            }
        }
        LiveVoiceToolCall::EndCall { reason } => {
            let close_reason = reason.unwrap_or_else(|| "user_ended".to_owned());
            (
                json!({ "ok": true, "ending": true, "reason": close_reason }),
                Some(close_reason),
            )
        }
    }
}

/// Opens a full-duplex upstream live voice session for the provider named in `config`.
#[cfg(feature = "hub-voice")]
pub async fn start_upstream(
    config: LiveVoiceSessionConfig,
    executor: Arc<dyn LiveVoiceToolExecutor>,
) -> Result<LiveVoiceUpstream, String> {
    match config.provider {
        LiveVoiceProvider::Gemini => super::gemini::start_session(config, executor).await,
        LiveVoiceProvider::Openai | LiveVoiceProvider::Codex => {
            super::openai::start_session(config, executor).await
        }
    }
}

/// Returns an explicit error when `hub-voice` was not compiled into this binary.
#[cfg(not(feature = "hub-voice"))]
pub async fn start_upstream(
    _config: LiveVoiceSessionConfig,
    _executor: Arc<dyn LiveVoiceToolExecutor>,
) -> Result<LiveVoiceUpstream, String> {
    Err(
        "This build has no live voice support compiled in (`hub-voice` feature disabled)."
            .to_owned(),
    )
}
