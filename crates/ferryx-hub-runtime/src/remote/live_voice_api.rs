//! Ferryx Live Voice V2 remote gateway routes (`/api/v1/voice/live/*`).
//!
//! All routes are guarded by `agent_control_service::http_device_async` so mirror devices are
//! refused and only admitted Control devices may create, stream, or stop live voice sessions.
//! API keys and Codex OAuth tokens stay strictly on the host.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::{
    extract::{
        rejection::JsonRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use ferryx_hub::live_voice::{
    resolve_session,
    session::{
        start_upstream, LiveVoiceDecisionAnswerResult, LiveVoiceSessionConfig,
        LiveVoiceToolExecutor, LiveVoiceUpstream,
    },
    tools::{build_system_instructions_with_context, sort_pending_decisions},
    LiveVoiceActiveSessionContext, LiveVoiceCaptionRole, LiveVoiceClientEvent,
    LiveVoiceConfigError, LiveVoiceHistoryItem, LiveVoicePendingDecision, LiveVoiceServerEvent,
    LiveVoiceSessionStartRequest, LiveVoiceSessionStartResponse, LiveVoiceSessionSummary,
    LiveVoiceTransport, LIVE_VOICE_IN_SAMPLE_RATE_HZ, LIVE_VOICE_MAX_PCM_FRAME_BYTES,
    LIVE_VOICE_MAX_TEXT_BYTES, LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
};
use ferryx_hub::supervisor::panel_contract::PanelSnapshot;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::agent_control::AgentControlOp;
use crate::daemon::protocol::SupervisorReadAction;
use crate::hub_runtime::chat_seams::HolderChannel as _;
use crate::hub_runtime::holder_forward::HolderCall;
use crate::remote::reference_chat::files as reference_files;
use crate::remote::reference_chat::types::ReferencePromptAnswer;
use crate::remote::server::{agent_control_service, machine_error, machine_error_with_details};
use crate::remote::state::RemoteGatewayState;

/// Max JSON request body size for `POST /api/v1/voice/live/sessions` (covers WebRTC SDP offers).
pub const LIVE_VOICE_SESSION_BODY_MAX: usize = 256 * 1024;

/// Bounded concurrency across pending + active live voice sessions on the gateway.
const MAX_LIVE_VOICE_SESSIONS: usize = 4;
/// Unclaimed `PcmWs` sessions expire if the WebSocket does not upgrade within this window.
const PENDING_SESSION_TTL: Duration = Duration::from_secs(60);
/// WebRTC registry entries are bounded in lifetime so abandoned offers cannot pin slots forever.
const WEBRTC_SESSION_TTL: Duration = Duration::from_secs(2 * 60 * 60);

const MAX_CONTEXT_TURNS: usize = 12;

enum RegistryEntryState {
    Pending {
        config: LiveVoiceSessionConfig,
        created_at: Instant,
    },
    Active {
        cancel_tx: watch::Sender<bool>,
    },
    WebRtc {
        created_at: Instant,
    },
}

struct RegistryEntry {
    device_id: String,
    state: RegistryEntryState,
}

#[derive(Debug)]
enum TakePendingError {
    NotFound,
    Forbidden,
    AlreadyActive,
}

#[derive(Debug)]
enum StopSessionError {
    Forbidden,
}

struct LiveVoiceRegistry {
    entries: Mutex<HashMap<String, RegistryEntry>>,
}

impl LiveVoiceRegistry {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn purge_expired_locked(entries: &mut HashMap<String, RegistryEntry>, now: Instant) {
        entries.retain(|_, entry| match &entry.state {
            RegistryEntryState::Pending { created_at, .. } => {
                now.saturating_duration_since(*created_at) < PENDING_SESSION_TTL
            }
            RegistryEntryState::WebRtc { created_at } => {
                now.saturating_duration_since(*created_at) < WEBRTC_SESSION_TTL
            }
            RegistryEntryState::Active { cancel_tx } => !*cancel_tx.borrow(),
        });
    }

    fn insert_pending(
        &self,
        session_id: String,
        device_id: String,
        config: LiveVoiceSessionConfig,
    ) -> Result<(), &'static str> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        Self::purge_expired_locked(&mut entries, now);
        if entries.len() >= MAX_LIVE_VOICE_SESSIONS {
            return Err("Too many active live voice sessions on this host (maximum 4).");
        }
        entries.insert(
            session_id,
            RegistryEntry {
                device_id,
                state: RegistryEntryState::Pending {
                    config,
                    created_at: now,
                },
            },
        );
        Ok(())
    }

    fn insert_webrtc(&self, session_id: String, device_id: String) -> Result<(), &'static str> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        Self::purge_expired_locked(&mut entries, now);
        if entries.len() >= MAX_LIVE_VOICE_SESSIONS {
            return Err("Too many active live voice sessions on this host (maximum 4).");
        }
        entries.insert(
            session_id,
            RegistryEntry {
                device_id,
                state: RegistryEntryState::WebRtc { created_at: now },
            },
        );
        Ok(())
    }

    fn claim_pending(
        &self,
        session_id: &str,
        device_id: &str,
    ) -> Result<(LiveVoiceSessionConfig, watch::Receiver<bool>), TakePendingError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Self::purge_expired_locked(&mut entries, Instant::now());
        let Some(entry) = entries.get(session_id) else {
            return Err(TakePendingError::NotFound);
        };
        if entry.device_id != device_id {
            return Err(TakePendingError::Forbidden);
        }
        if !matches!(entry.state, RegistryEntryState::Pending { .. }) {
            return Err(TakePendingError::AlreadyActive);
        }
        let removed = entries
            .remove(session_id)
            .ok_or(TakePendingError::NotFound)?;
        let RegistryEntryState::Pending { config, .. } = removed.state else {
            return Err(TakePendingError::AlreadyActive);
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        entries.insert(
            session_id.to_owned(),
            RegistryEntry {
                device_id: removed.device_id,
                state: RegistryEntryState::Active { cancel_tx },
            },
        );
        Ok((config, cancel_rx))
    }

    fn stop(&self, session_id: &str, device_id: &str) -> Result<bool, StopSessionError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Self::purge_expired_locked(&mut entries, Instant::now());
        if let Some(entry) = entries.get(session_id) {
            if entry.device_id != device_id {
                return Err(StopSessionError::Forbidden);
            }
        } else {
            return Ok(false);
        }
        if let Some(entry) = entries.remove(session_id) {
            if let RegistryEntryState::Active { cancel_tx } = entry.state {
                let _ = cancel_tx.send(true);
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn remove(&self, session_id: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.remove(session_id);
    }
}

fn registry() -> &'static Arc<LiveVoiceRegistry> {
    static REGISTRY: OnceLock<Arc<LiveVoiceRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(LiveVoiceRegistry::new()))
}

fn no_store_value(value: impl serde::Serialize) -> Response {
    match serde_json::to_value(value) {
        Ok(json_val) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json_val),
        )
            .into_response(),
        Err(_) => machine_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"),
    }
}

fn config_error_response(error: LiveVoiceConfigError) -> Response {
    let (status, code) = match &error {
        LiveVoiceConfigError::Unavailable(_) => {
            (StatusCode::SERVICE_UNAVAILABLE, "VOICE_UNAVAILABLE")
        }
        LiveVoiceConfigError::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
    };
    machine_error_with_details(status, code, error.message(), serde_json::Map::new())
}

/// Extracts and sorts pending decisions from a [`PanelSnapshot`], combining escalated decisions
/// with any session-level `pending_prompt` not already listed.
pub(crate) fn extract_pending_decisions(panel: &PanelSnapshot) -> Vec<LiveVoicePendingDecision> {
    let titles: HashMap<&str, &str> = panel
        .sessions
        .iter()
        .map(|s| (s.session_ref.as_str(), s.title.as_str()))
        .collect();

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut decisions = Vec::new();

    for esc in &panel.decisions {
        let session_ref = esc.session_ref.as_str().to_owned();
        let prompt_id = esc.prompt.prompt_id.clone();
        if seen.insert((session_ref.clone(), prompt_id.clone())) {
            let title = titles
                .get(session_ref.as_str())
                .copied()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(session_ref.as_str())
                .to_owned();
            decisions.push(LiveVoicePendingDecision {
                session_ref,
                title,
                kind: esc.prompt.kind.clone(),
                question: esc.prompt.question.clone(),
                command: esc.prompt.command.clone(),
                prompt_id,
                screen_revision: esc.prompt.screen_revision.clone(),
                options: esc.prompt.options.clone(),
            });
        }
    }

    for session in &panel.sessions {
        let Some(prompt) = &session.pending_prompt else {
            continue;
        };
        let session_ref = session.session_ref.as_str().to_owned();
        let prompt_id = prompt.prompt_id.clone();
        if seen.insert((session_ref.clone(), prompt_id.clone())) {
            let title = if session.title.trim().is_empty() {
                session_ref.clone()
            } else {
                session.title.clone()
            };
            decisions.push(LiveVoicePendingDecision {
                session_ref,
                title,
                kind: prompt.kind.clone(),
                question: prompt.question.clone(),
                command: prompt.command.clone(),
                prompt_id,
                screen_revision: prompt.screen_revision.clone(),
                options: prompt.options.clone(),
            });
        }
    }

    sort_pending_decisions(&decisions)
}

/// Builds an optional active-tab context from a [`LiveVoiceSessionStartRequest`], stripping
/// control characters and capping field lengths to prevent system-prompt injection.
pub(crate) fn active_session_from_request(
    request: &LiveVoiceSessionStartRequest,
) -> Option<LiveVoiceActiveSessionContext> {
    fn clean(raw: &str, max_chars: usize) -> Option<String> {
        let normalized: String = raw
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let collapsed = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return None;
        }
        Some(collapsed.chars().take(max_chars).collect())
    }
    let session_ref = request
        .active_session_ref
        .as_deref()
        .and_then(|value| clean(value, 160))?;
    let title = request
        .active_session_title
        .as_deref()
        .and_then(|value| clean(value, 160));
    Some(LiveVoiceActiveSessionContext { session_ref, title })
}

/// Maps fleet sessions from a [`PanelSnapshot`] into concise live-voice session summaries.
pub(crate) fn extract_session_summaries(panel: &PanelSnapshot) -> Vec<LiveVoiceSessionSummary> {
    panel
        .sessions
        .iter()
        .map(|session| {
            let session_ref = session.session_ref.as_str().to_owned();
            let title = {
                let trimmed = session.title.trim();
                if trimmed.is_empty() {
                    session_ref.clone()
                } else {
                    trimmed.to_owned()
                }
            };
            let host_label = {
                let trimmed = session.host_label.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            let agent = {
                let trimmed = session.agent.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            LiveVoiceSessionSummary {
                session_ref,
                title,
                state: session.state.clone(),
                host_label,
                agent,
            }
        })
        .collect()
}

/// The newest [`MAX_CONTEXT_TURNS`] messages of the app transcript, the conversation a live voice
/// session continues. `page` is a transcript page read with a negative cursor.
pub(crate) fn history_from_transcript(page: &Value) -> Vec<LiveVoiceHistoryItem> {
    let Some(messages) = page.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut items: Vec<LiveVoiceHistoryItem> = messages
        .iter()
        .filter_map(|message| {
            let role = match message.get("role").and_then(Value::as_str)? {
                "owner" => LiveVoiceCaptionRole::User,
                "supervisor" => LiveVoiceCaptionRole::Assistant,
                _ => return None,
            };
            let text = message.get("text").and_then(Value::as_str)?.trim();
            (!text.is_empty()).then(|| LiveVoiceHistoryItem {
                role,
                text: text.to_owned(),
            })
        })
        .collect();
    items.split_off(items.len().saturating_sub(MAX_CONTEXT_TURNS))
}

/// What the owner said, as it is sent: the sessions he names lead the text.
pub(crate) fn spoken_prompt(text: String, mentions: &[String]) -> String {
    if mentions.is_empty() {
        return text;
    }
    let prefix = mentions
        .iter()
        .map(|mention| {
            let trimmed = mention.trim();
            if trimmed.starts_with('@') {
                trimmed.to_owned()
            } else {
                format!("@{trimmed}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("{prefix} {text}")
}

/// A request id of a spoken message, which the message route steers into a running turn.
pub(crate) fn spoken_request_id() -> String {
    format!(
        "{}{}",
        ferryx_hub::supervisor::transcript::SPOKEN_PREFIX,
        uuid::Uuid::new_v4()
    )
}

/// The text a voice model speaks for one converse answer.
pub(crate) fn extract_spoken_reply(value: &Value) -> Result<String, String> {
    if value.get("silent").and_then(Value::as_bool) == Some(true) {
        return Ok(
            "There is nothing separate to say about that; a request already running covers it."
                .to_owned(),
        );
    }
    value
        .pointer("/reply/text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "The supervisor answered without a reply.".to_owned())
}

/// One spoken message through the holder of the supervisor: here, or forwarded from a standby.
async fn gateway_converse(
    state: &Arc<RemoteGatewayState>,
    device_id: &str,
    text: String,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    let request_id = spoken_request_id();
    let channel = crate::hub_runtime::chat_seams::LinkHolderChannel;
    if channel.holder().is_some() {
        return channel
            .send(HolderCall::Converse {
                text,
                mentions: Vec::new(),
                request_id,
                question_id: None,
            })
            .await;
    }
    crate::hub_runtime::supervisor_converse(
        state,
        crate::hub_runtime::SupervisorCaller::Remote {
            device_id: device_id.to_owned(),
        },
        ferryx_hub::supervisor::transcript::ConverseInput {
            text,
            mentions: Vec::new(),
            request_id,
            question_id: None,
        },
    )
    .await
}

async fn gateway_voice_history(state: &Arc<RemoteGatewayState>) -> Vec<LiveVoiceHistoryItem> {
    let channel = crate::hub_runtime::chat_seams::LinkHolderChannel;
    let page = if channel.holder().is_some() {
        channel
            .send(HolderCall::Read(SupervisorReadAction::Transcript {
                cursor: Some(-1),
            }))
            .await
    } else {
        crate::hub_runtime::supervisor_transcript(state, -1).await
    };
    match page {
        Ok(page) => history_from_transcript(&page),
        Err(failure) => {
            tracing::warn!(code = %failure.code, "live voice starts without the earlier conversation");
            Vec::new()
        }
    }
}

async fn load_gateway_pending_decisions(
    state: &Arc<RemoteGatewayState>,
) -> Vec<LiveVoicePendingDecision> {
    let panel = crate::hub_runtime::supervisor_panel(state).await;
    extract_pending_decisions(&panel)
}

struct GatewayToolExecutor {
    state: Arc<RemoteGatewayState>,
    device_id: String,
}

#[async_trait]
impl LiveVoiceToolExecutor for GatewayToolExecutor {
    async fn ask_supervisor(&self, text: String, mentions: Vec<String>) -> Result<String, String> {
        let prompt = spoken_prompt(text, &mentions);
        let value = gateway_converse(&self.state, &self.device_id, prompt)
            .await
            .map_err(|failure| format!("{}: {}", failure.code, failure.message))?;
        extract_spoken_reply(&value)
    }

    async fn list_pending_decisions(&self) -> Result<Vec<LiveVoicePendingDecision>, String> {
        Ok(load_gateway_pending_decisions(&self.state).await)
    }

    async fn answer_decision(
        &self,
        session_ref: String,
        prompt_id: String,
        option_index: usize,
    ) -> Result<LiveVoiceDecisionAnswerResult, String> {
        let current = load_gateway_pending_decisions(&self.state).await;
        let matching = current
            .iter()
            .find(|d| d.session_ref == session_ref && d.prompt_id == prompt_id)
            .ok_or_else(|| {
                format!(
                    "Decision `{prompt_id}` on `{session_ref}` is no longer pending; call list_pending_decisions to refresh."
                )
            })?;

        if option_index >= matching.options.len() {
            return Err(format!(
                "option_index {option_index} is out of range (valid options: 0..{})",
                matching.options.len()
            ));
        }

        let chosen_label = matching.options[option_index].clone();
        let screen_revision = matching.screen_revision.clone().unwrap_or_default();
        let option_u32 =
            u32::try_from(option_index).map_err(|_| "option_index exceeds u32 range".to_owned())?;

        if prompt_id.starts_with(ferryx_hub_proto::supervisor::recovery::CARD_PREFIX) {
            let op = AgentControlOp::Answer {
                session_id: session_ref.clone(),
                prompt_id: prompt_id.clone(),
                screen_revision,
                answer: ReferencePromptAnswer {
                    option_index: Some(option_u32),
                    ..Default::default()
                },
                request_id: Some(uuid::Uuid::new_v4().to_string()),
            };
            match agent_control_service::recovery_card_answer(&op).await {
                Some(Ok(_)) => {
                    return Ok(LiveVoiceDecisionAnswerResult {
                        session_ref,
                        prompt_id,
                        option_index,
                        summary: format!("Answered recovery card with \"{chosen_label}\"."),
                    });
                }
                Some(Err(err)) => return Err(err.message),
                None => {
                    return Err("That recovery card is no longer open.".to_owned());
                }
            }
        }

        let (host_id, session_id) = agent_control_service::agent_target(
            &session_ref,
            &reference_files::reference_host_id(),
        )
        .map_err(|err| err.message)?;

        let op = AgentControlOp::Answer {
            session_id,
            prompt_id: prompt_id.clone(),
            screen_revision,
            answer: ReferencePromptAnswer {
                option_index: Some(option_u32),
                ..Default::default()
            },
            request_id: Some(uuid::Uuid::new_v4().to_string()),
        };

        match host_id {
            None => {
                agent_control_service::handle_as(&self.state, op, &self.device_id, None)
                    .await
                    .map_err(|err| err.message)?;
            }
            Some(paired_host_id) => {
                let hosts = self.state.paired_hosts().ok_or_else(|| {
                    "Paired host service is not available on this daemon.".to_owned()
                })?;
                match agent_control_service::forward_daemon(
                    &self.state,
                    &hosts,
                    paired_host_id,
                    op,
                    None,
                )
                .await
                {
                    crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
                    | crate::daemon::protocol::DaemonResponse::SupervisorControlOk { .. } => {}
                    crate::daemon::protocol::DaemonResponse::Error { message, .. } => {
                        return Err(message);
                    }
                    _ => {
                        return Err("Unexpected response from paired host.".to_owned());
                    }
                }
            }
        }

        Ok(LiveVoiceDecisionAnswerResult {
            session_ref,
            prompt_id,
            option_index,
            summary: format!("Selected \"{chosen_label}\"."),
        })
    }

    async fn list_sessions(&self) -> Result<Vec<LiveVoiceSessionSummary>, String> {
        let panel = crate::hub_runtime::supervisor_panel(&self.state).await;
        Ok(extract_session_summaries(&panel))
    }

    async fn send_message_to_session(
        &self,
        session_ref: String,
        text: String,
    ) -> Result<String, String> {
        let session_ref = session_ref.trim().to_owned();
        let text = text.trim().to_owned();
        if session_ref.is_empty() {
            return Err("session_ref must not be empty.".to_owned());
        }
        if text.is_empty() {
            return Err("text must not be empty.".to_owned());
        }

        let (host_id, session_id) = agent_control_service::agent_target(
            &session_ref,
            &reference_files::reference_host_id(),
        )
        .map_err(|err| err.message)?;

        let op = AgentControlOp::Send {
            session_id,
            text,
            request_id: Some(uuid::Uuid::new_v4().to_string()),
            expected_conversation_id: None,
            receipt: false,
        };

        match host_id {
            None => {
                agent_control_service::handle_as(&self.state, op, &self.device_id, None)
                    .await
                    .map_err(|err| err.message)?;
            }
            Some(paired_host_id) => {
                let hosts = self.state.paired_hosts().ok_or_else(|| {
                    "Paired host service is not available on this daemon.".to_owned()
                })?;
                match agent_control_service::forward_daemon(
                    &self.state,
                    &hosts,
                    paired_host_id,
                    op,
                    None,
                )
                .await
                {
                    crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
                    | crate::daemon::protocol::DaemonResponse::SupervisorControlOk { .. } => {}
                    crate::daemon::protocol::DaemonResponse::Error { message, .. } => {
                        return Err(message);
                    }
                    _ => {
                        return Err("Unexpected response from paired host.".to_owned());
                    }
                }
            }
        }

        Ok(format!("Sent message to {session_ref}."))
    }
}

/// `GET /api/v1/voice/live/capabilities`
pub(crate) async fn http_capabilities(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, false).await {
        return response;
    }
    match ferryx_foundation::blocking::run_blocking(|| Ok(ferryx_hub::live_voice::capabilities()))
        .await
    {
        Ok(caps) => no_store_value(caps),
        Err(_) => machine_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"),
    }
}

/// `POST /api/v1/voice/live/sessions`
pub(crate) async fn http_create_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<LiveVoiceSessionStartRequest>, JsonRejection>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let Ok(Json(request)) = body else {
        return machine_error_with_details(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "the body must be a valid LiveVoiceSessionStartRequest JSON object",
            serde_json::Map::new(),
        );
    };

    let resolved = match resolve_session(&request) {
        Ok(resolved) => resolved,
        Err(error) => return config_error_response(error),
    };

    let history = gateway_voice_history(&state).await;

    let pending_decisions = if request.include_pending_decisions {
        load_gateway_pending_decisions(&state).await
    } else {
        Vec::new()
    };
    let pending_decision_count = pending_decisions.len();
    let active_session = active_session_from_request(&request);
    let instructions = build_system_instructions_with_context(
        request.locale.as_deref(),
        &history,
        &pending_decisions,
        active_session.as_ref(),
    );

    let session_id = uuid::Uuid::new_v4().to_string();

    if resolved.transport == LiveVoiceTransport::OpenaiWebrtc {
        let sdp_answer = match negotiate_webrtc_answer(&resolved, &instructions, &request).await {
            Ok(answer) => answer,
            Err((status, code, message)) => {
                return machine_error_with_details(status, code, &message, serde_json::Map::new());
            }
        };
        if let Err(message) = registry().insert_webrtc(session_id.clone(), device.id) {
            return machine_error_with_details(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                message,
                serde_json::Map::new(),
            );
        }
        return no_store_value(LiveVoiceSessionStartResponse {
            session_id,
            provider: resolved.provider,
            transport: resolved.transport,
            model: resolved.model,
            voice: resolved.voice,
            sample_rate_in_hz: LIVE_VOICE_IN_SAMPLE_RATE_HZ,
            sample_rate_out_hz: LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
            thread_id: None,
            pending_decision_count,
            sdp_answer: Some(sdp_answer),
        });
    }

    let session_config = LiveVoiceSessionConfig {
        session_id: session_id.clone(),
        provider: resolved.provider,
        model: resolved.model.clone(),
        voice: resolved.voice.clone(),
        instructions,
        pending_decision_count,
        credentials: resolved.credentials,
        ws_url_override: None,
    };

    if let Err(message) = registry().insert_pending(session_id.clone(), device.id, session_config) {
        return machine_error_with_details(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            message,
            serde_json::Map::new(),
        );
    }

    no_store_value(LiveVoiceSessionStartResponse {
        session_id,
        provider: resolved.provider,
        transport: resolved.transport,
        model: resolved.model,
        voice: resolved.voice,
        sample_rate_in_hz: LIVE_VOICE_IN_SAMPLE_RATE_HZ,
        sample_rate_out_hz: LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
        thread_id: None,
        pending_decision_count,
        sdp_answer: None,
    })
}

#[cfg(feature = "hub-voice")]
async fn negotiate_webrtc_answer(
    resolved: &ferryx_hub::live_voice::ResolvedLiveVoiceSession,
    instructions: &str,
    request: &LiveVoiceSessionStartRequest,
) -> Result<String, (StatusCode, &'static str, String)> {
    let ferryx_hub::live_voice::LiveVoiceCredentials::OpenaiApiKey(api_key) = &resolved.credentials
    else {
        return Err((
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "OpenAI WebRTC transport requires OpenAI API key credentials.".to_owned(),
        ));
    };
    let sdp_offer = request.sdp_offer.as_deref().unwrap_or_default();
    ferryx_hub::live_voice::openai::negotiate_openai_webrtc(
        api_key,
        &resolved.model,
        &resolved.voice,
        instructions,
        sdp_offer,
    )
    .await
    .map_err(|message| (StatusCode::BAD_GATEWAY, "VOICE_PROVIDER_FAILED", message))
}

#[cfg(not(feature = "hub-voice"))]
async fn negotiate_webrtc_answer(
    _resolved: &ferryx_hub::live_voice::ResolvedLiveVoiceSession,
    _instructions: &str,
    _request: &LiveVoiceSessionStartRequest,
) -> Result<String, (StatusCode, &'static str, String)> {
    Err((
        StatusCode::SERVICE_UNAVAILABLE,
        "VOICE_UNAVAILABLE",
        "This build has no live voice support compiled in (`hub-voice` feature disabled)."
            .to_owned(),
    ))
}

/// `GET /api/v1/voice/live/{sessionId}` (WebSocket upgrade)
pub(crate) async fn ws_session(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let revocation = match state.auth_manager.device_revocation(&device.id) {
        Ok(rx) => rx,
        Err(_) => {
            return machine_error_with_details(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "invalid or revoked token",
                serde_json::Map::new(),
            );
        }
    };

    let (config, stop_rx) = match registry().claim_pending(&session_id, &device.id) {
        Ok(claimed) => claimed,
        Err(TakePendingError::NotFound) => {
            return machine_error_with_details(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "live voice session not found or expired",
                serde_json::Map::new(),
            );
        }
        Err(TakePendingError::Forbidden) => {
            return machine_error_with_details(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "live voice session belongs to another device",
                serde_json::Map::new(),
            );
        }
        Err(TakePendingError::AlreadyActive) => {
            return machine_error_with_details(
                StatusCode::CONFLICT,
                "CONTROL_CONFLICT",
                "live voice session is already connected",
                serde_json::Map::new(),
            );
        }
    };

    let executor: Arc<dyn LiveVoiceToolExecutor> = Arc::new(GatewayToolExecutor {
        state: Arc::clone(&state),
        device_id: device.id,
    });

    let cleanup_id = session_id.clone();
    ws.max_message_size(LIVE_VOICE_MAX_PCM_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            serve_session_socket(socket, config, executor, stop_rx, Some(revocation)).await;
            registry().remove(&cleanup_id);
        })
}

/// `POST /api/v1/voice/live/{sessionId}/stop`
pub(crate) async fn http_stop_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    let device = match agent_control_service::http_device_async(&state, &headers, true).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    match registry().stop(&session_id, &device.id) {
        Ok(_) => no_store_value(json!({ "stopped": true })),
        Err(StopSessionError::Forbidden) => machine_error_with_details(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "live voice session belongs to another device",
            serde_json::Map::new(),
        ),
    }
}

/// Opens the upstream provider session and pumps frames between `socket` and the provider.
/// Reused by both the remote gateway WebSocket route and the desktop loopback WebSocket server.
pub(crate) async fn serve_session_socket(
    mut socket: WebSocket,
    config: LiveVoiceSessionConfig,
    executor: Arc<dyn LiveVoiceToolExecutor>,
    stop_rx: watch::Receiver<bool>,
    revocation_rx: Option<watch::Receiver<bool>>,
) {
    let upstream = match start_upstream(config, executor).await {
        Ok(upstream) => upstream,
        Err(message) => {
            send_server_event(
                &mut socket,
                &LiveVoiceServerEvent::Error {
                    code: "VOICE_PROVIDER_FAILED".to_owned(),
                    message: message.clone(),
                },
            )
            .await;
            send_server_event(
                &mut socket,
                &LiveVoiceServerEvent::Closed {
                    reason: "upstream_connect_failed".to_owned(),
                },
            )
            .await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    };

    bridge_ws_to_upstream(socket, upstream, Some(stop_rx), revocation_rx).await;
}

async fn send_server_event(socket: &mut WebSocket, event: &LiveVoiceServerEvent) -> bool {
    let Ok(payload) = serde_json::to_string(event) else {
        return false;
    };
    socket.send(Message::Text(payload.into())).await.is_ok()
}

async fn wait_watch_true(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(watch_rx) => {
            let _ = watch_rx.wait_for(|flag| *flag).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Full-duplex pump between an Axum client [`WebSocket`] and a [`LiveVoiceUpstream`].
pub(crate) async fn bridge_ws_to_upstream(
    mut socket: WebSocket,
    upstream: LiveVoiceUpstream,
    mut stop_rx: Option<watch::Receiver<bool>>,
    mut revocation_rx: Option<watch::Receiver<bool>>,
) {
    let (sender, mut receiver, cancel_handle) = upstream.split();
    let mut pcm_out_closed = false;

    loop {
        tokio::select! {
            biased;

            _ = wait_watch_true(&mut revocation_rx) => {
                cancel_handle.cancel();
                send_server_event(
                    &mut socket,
                    &LiveVoiceServerEvent::Closed {
                        reason: "device_revoked".to_owned(),
                    },
                ).await;
                break;
            }

            _ = wait_watch_true(&mut stop_rx) => {
                cancel_handle.cancel();
                send_server_event(
                    &mut socket,
                    &LiveVoiceServerEvent::Closed {
                        reason: "stopped".to_owned(),
                    },
                ).await;
                break;
            }

            pcm_out = receiver.pcm_out_rx.recv(), if !pcm_out_closed => {
                match pcm_out {
                    Some(bytes) => {
                        if socket.send(Message::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        pcm_out_closed = true;
                    }
                }
            }

            server_event = receiver.server_event_rx.recv() => {
                match server_event {
                    Some(event) => {
                        let is_closed = matches!(event, LiveVoiceServerEvent::Closed { .. });
                        if !send_server_event(&mut socket, &event).await || is_closed {
                            break;
                        }
                    }
                    None => break,
                }
            }

            incoming = socket.recv() => {
                let Some(frame) = incoming else {
                    break;
                };
                let Ok(frame) = frame else {
                    break;
                };
                match frame {
                    Message::Binary(bytes) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        if bytes.len() > LIVE_VOICE_MAX_PCM_FRAME_BYTES {
                            let _ = send_server_event(
                                &mut socket,
                                &LiveVoiceServerEvent::Error {
                                    code: "FRAME_TOO_LARGE".to_owned(),
                                    message: format!(
                                        "PCM frame exceeded maximum size of {LIVE_VOICE_MAX_PCM_FRAME_BYTES} bytes"
                                    ),
                                },
                            )
                            .await;
                            continue;
                        }
                        if sender.pcm_in_tx.send(bytes.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Message::Text(text) => {
                        if text.len() > LIVE_VOICE_MAX_TEXT_BYTES {
                            let _ = send_server_event(
                                &mut socket,
                                &LiveVoiceServerEvent::Error {
                                    code: "TEXT_TOO_LARGE".to_owned(),
                                    message: format!(
                                        "Text event exceeded maximum size of {LIVE_VOICE_MAX_TEXT_BYTES} bytes"
                                    ),
                                },
                            )
                            .await;
                            continue;
                        }
                        match serde_json::from_str::<LiveVoiceClientEvent>(text.as_str()) {
                            Ok(event) => {
                                if sender.client_event_tx.send(event).await.is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                let _ = send_server_event(
                                    &mut socket,
                                    &LiveVoiceServerEvent::Error {
                                        code: "INVALID_EVENT".to_owned(),
                                        message: format!("Invalid client event JSON: {error}"),
                                    },
                                )
                                .await;
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                }
            }
        }
    }

    drop(sender);
    cancel_handle.finish().await;
    let _ = socket.send(Message::Close(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_hub::live_voice::{LiveVoiceCredentials, LiveVoiceProvider};

    fn dummy_config(id: &str) -> LiveVoiceSessionConfig {
        LiveVoiceSessionConfig {
            session_id: id.to_owned(),
            provider: LiveVoiceProvider::Openai,
            model: "gpt-realtime".to_owned(),
            voice: "marin".to_owned(),
            instructions: "test".to_owned(),
            pending_decision_count: 0,
            credentials: LiveVoiceCredentials::OpenaiApiKey("sk-test".to_owned()),
            ws_url_override: None,
        }
    }

    #[test]
    fn registry_enforces_owner_device_single_claim_and_max_concurrency() {
        let reg = LiveVoiceRegistry::new();
        for idx in 0..MAX_LIVE_VOICE_SESSIONS {
            reg.insert_pending(
                format!("s-{idx}"),
                "dev-1".into(),
                dummy_config(&format!("s-{idx}")),
            )
            .expect("slot available");
        }
        assert!(reg
            .insert_pending(
                "s-overflow".into(),
                "dev-1".into(),
                dummy_config("s-overflow")
            )
            .is_err());

        // Foreign device cannot claim or stop.
        assert!(matches!(
            reg.claim_pending("s-0", "dev-other"),
            Err(TakePendingError::Forbidden)
        ));
        assert!(matches!(
            reg.stop("s-0", "dev-other"),
            Err(StopSessionError::Forbidden)
        ));

        // Owner claims once; second claim fails with AlreadyActive.
        let (_, stop_rx) = reg.claim_pending("s-0", "dev-1").expect("owner claim");
        assert!(!*stop_rx.borrow());
        assert!(matches!(
            reg.claim_pending("s-0", "dev-1"),
            Err(TakePendingError::AlreadyActive)
        ));

        // Owner stop flips watch channel and frees the slot.
        assert!(reg.stop("s-0", "dev-1").unwrap());
        assert!(*stop_rx.borrow());
        assert!(reg
            .insert_pending(
                "s-replacement".into(),
                "dev-1".into(),
                dummy_config("s-replacement")
            )
            .is_ok());
    }

    #[test]
    fn voice_history_is_the_newest_app_transcript_and_replies_are_spoken_as_stored() {
        let messages: Vec<Value> = (0..MAX_CONTEXT_TURNS + 1)
            .map(|index| json!({ "role": "owner", "text": format!("said {index}") }))
            .chain([json!({ "role": "supervisor", "text": "All tests green." })])
            .collect();
        let history = history_from_transcript(&json!({ "messages": messages }));
        assert_eq!(history.len(), MAX_CONTEXT_TURNS);
        assert_eq!(history[0].role, LiveVoiceCaptionRole::User);
        assert_eq!(history[0].text, "said 2");
        assert_eq!(
            history[MAX_CONTEXT_TURNS - 1].role,
            LiveVoiceCaptionRole::Assistant
        );

        assert_eq!(
            extract_spoken_reply(&json!({ "reply": { "text": "All tests green." } })),
            Ok("All tests green.".to_owned())
        );
        assert!(
            extract_spoken_reply(&json!({ "reply": null, "silent": true }))
                .is_ok_and(|said| said.contains("already running"))
        );
        assert!(extract_spoken_reply(&json!({ "reply": null })).is_err());
        assert_eq!(
            spoken_prompt("status?".to_owned(), &["pro".to_owned(), "@air".to_owned()]),
            "@pro @air status?"
        );
        assert!(spoken_request_id().starts_with("voice:"));
    }

    #[test]
    fn extract_session_summaries_maps_panel_sessions_and_handles_blank_fields() {
        let panel: PanelSnapshot = serde_json::from_value(json!({
            "decisions": [],
            "handling": [],
            "sessions": [
                {
                    "sessionRef": "local:pane-1",
                    "hostId": "local",
                    "hostLabel": "MacBook Pro",
                    "title": "  backend api  ",
                    "cwd": "/repo",
                    "agent": "codex",
                    "state": "idle",
                    "stateSource": "hook",
                    "stateSinceMs": null,
                    "screenChangedAtMs": null,
                    "pendingPrompt": null,
                    "lastAssistantLine": null,
                    "updatedAtMs": 1000,
                    "stale": false
                },
                {
                    "sessionRef": "remote-1:pane-2",
                    "hostId": "remote-1",
                    "hostLabel": "   ",
                    "title": "",
                    "cwd": "/srv",
                    "agent": "",
                    "state": "working",
                    "stateSource": "screen",
                    "stateSinceMs": null,
                    "screenChangedAtMs": null,
                    "pendingPrompt": null,
                    "lastAssistantLine": null,
                    "updatedAtMs": 2000,
                    "stale": false
                }
            ],
            "log": [],
            "rules": [],
            "paused": false,
            "setupRequired": false
        }))
        .expect("panel fixture deserializes");

        let summaries = extract_session_summaries(&panel);
        assert_eq!(summaries.len(), 2);
        assert_eq!(
            summaries[0],
            LiveVoiceSessionSummary {
                session_ref: "local:pane-1".to_owned(),
                title: "backend api".to_owned(),
                state: "idle".to_owned(),
                host_label: Some("MacBook Pro".to_owned()),
                agent: Some("codex".to_owned()),
            }
        );
        assert_eq!(
            summaries[1],
            LiveVoiceSessionSummary {
                session_ref: "remote-1:pane-2".to_owned(),
                title: "remote-1:pane-2".to_owned(),
                state: "working".to_owned(),
                host_label: None,
                agent: None,
            }
        );
    }

    #[test]
    fn active_session_from_request_trims_and_ignores_blank_refs() {
        let empty = LiveVoiceSessionStartRequest::default();
        assert_eq!(active_session_from_request(&empty), None);

        let populated = LiveVoiceSessionStartRequest {
            active_session_ref: Some("  local:pane-7  ".to_owned()),
            active_session_title: Some("  Voice Fix  ".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            active_session_from_request(&populated),
            Some(LiveVoiceActiveSessionContext {
                session_ref: "local:pane-7".to_owned(),
                title: Some("Voice Fix".to_owned()),
            })
        );
    }
}
