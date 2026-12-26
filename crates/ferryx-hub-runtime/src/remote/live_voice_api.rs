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
    tools::{build_system_instructions, sort_pending_decisions},
    LiveVoiceCaptionRole, LiveVoiceClientEvent, LiveVoiceConfigError, LiveVoiceHistoryItem,
    LiveVoicePendingDecision, LiveVoiceServerEvent, LiveVoiceSessionStartRequest,
    LiveVoiceSessionStartResponse, LiveVoiceTransport, LIVE_VOICE_IN_SAMPLE_RATE_HZ,
    LIVE_VOICE_MAX_PCM_FRAME_BYTES, LIVE_VOICE_MAX_TEXT_BYTES, LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
};
use ferryx_hub::supervisor::panel_contract::PanelSnapshot;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp};
use ferryx_hub::supervisor_chat::{CreateThreadInput, SendTurnInput, ThreadListQuery};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex as AsyncMutex};

use crate::agent_control::AgentControlOp;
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
        thread_id: Option<String>,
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
        thread_id: Option<String>,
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
                    thread_id,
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
    ) -> Result<
        (
            LiveVoiceSessionConfig,
            Option<String>,
            watch::Receiver<bool>,
        ),
        TakePendingError,
    > {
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
        let RegistryEntryState::Pending {
            config, thread_id, ..
        } = removed.state
        else {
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
        Ok((config, thread_id, cancel_rx))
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

/// Extracts recent [`LiveVoiceHistoryItem`] entries from a `ThreadDetail` JSON value.
pub(crate) fn extract_history_from_thread_detail(detail: &Value) -> Vec<LiveVoiceHistoryItem> {
    let Some(turns) = detail.get("turns").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for turn in turns {
        if turn
            .get("failureNote")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let role = match turn.get("role").and_then(Value::as_str).unwrap_or_default() {
            "user" => LiveVoiceCaptionRole::User,
            "assistant" => LiveVoiceCaptionRole::Assistant,
            _ => continue,
        };
        let content = turn
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if content.is_empty() {
            continue;
        }
        items.push(LiveVoiceHistoryItem {
            role,
            text: content.to_owned(),
        });
    }
    if items.len() > MAX_CONTEXT_TURNS {
        items.split_off(items.len() - MAX_CONTEXT_TURNS)
    } else {
        items
    }
}

/// Picks an existing matching top-level thread id from a `ListThreads` JSON response.
pub(crate) fn find_matching_voice_thread_id(
    list_response: &Value,
    requested_title: Option<&str>,
) -> Option<String> {
    let threads = list_response.get("threads").and_then(Value::as_array)?;
    let preferred_title = requested_title.map(str::trim).filter(|t| !t.is_empty());

    if let Some(target) = preferred_title {
        if let Some(found) = threads.iter().find(|t| {
            t.get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| title.trim().eq_ignore_ascii_case(target))
        }) {
            if let Some(id) = found.get("threadId").and_then(Value::as_str) {
                return Some(id.to_owned());
            }
        }
    }

    for candidate in ["Car", "Live Voice"] {
        if let Some(found) = threads.iter().find(|t| {
            t.get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| title.trim().eq_ignore_ascii_case(candidate))
        }) {
            if let Some(id) = found.get("threadId").and_then(Value::as_str) {
                return Some(id.to_owned());
            }
        }
    }
    None
}

async fn resolve_gateway_thread_and_history(
    state: &Arc<RemoteGatewayState>,
    device_id: &str,
    requested_thread_id: Option<&str>,
    requested_title: Option<&str>,
) -> (Option<String>, Vec<LiveVoiceHistoryItem>) {
    let caller = || ChatCaller::Device(device_id.to_owned());

    let mut thread_id = requested_thread_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);

    if thread_id.is_none() {
        let list_op = ChatOp::ListThreads {
            query: ThreadListQuery {
                top_level_only: true,
                limit: Some(50),
                ..Default::default()
            },
        };
        if let Ok(list_val) =
            crate::hub_runtime::chat_dispatch::handle(state, list_op, caller()).await
        {
            thread_id = find_matching_voice_thread_id(&list_val, requested_title);
        }
        if thread_id.is_none() {
            let desired_title = requested_title
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Live Voice")
                .to_owned();
            let create_op = ChatOp::CreateThread {
                input: CreateThreadInput {
                    title: Some(desired_title),
                    ..Default::default()
                },
            };
            if let Ok(created) =
                crate::hub_runtime::chat_dispatch::handle(state, create_op, caller()).await
            {
                thread_id = created
                    .get("threadId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    }

    let history = if let Some(tid) = thread_id.as_deref() {
        let detail_op = ChatOp::ThreadDetail {
            thread_id: tid.to_owned(),
        };
        match crate::hub_runtime::chat_dispatch::handle(state, detail_op, caller()).await {
            Ok(detail) => extract_history_from_thread_detail(&detail),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    (thread_id, history)
}

async fn load_gateway_pending_decisions(
    state: &Arc<RemoteGatewayState>,
) -> Vec<LiveVoicePendingDecision> {
    let panel = crate::hub_runtime::supervisor_panel(state).await;
    extract_pending_decisions(&panel)
}

/// Formats a supervisor chat `SendTurn` response JSON into a concise text reply for voice models.
pub(crate) fn extract_supervisor_turn_reply(value: &Value) -> Result<String, String> {
    if let Some(status) = value.get("status").and_then(Value::as_str) {
        match status {
            "queued" => {
                return Ok(
                    "Your request has been queued for the supervisor and will run once connected."
                        .to_owned(),
                );
            }
            "running" => {
                return Ok(
                    "The supervisor accepted your request and is working on it now.".to_owned(),
                );
            }
            "error" => {
                let err = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("The supervisor turn failed.");
                return Err(err.to_owned());
            }
            _ => {}
        }
    }
    if let Some(reply) = value
        .pointer("/assistantTurn/content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(reply.to_owned());
    }
    if let Some(err) = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Err(err.to_owned());
    }
    Ok("The supervisor finished processing your request.".to_owned())
}

struct GatewayToolExecutor {
    state: Arc<RemoteGatewayState>,
    device_id: String,
    thread_id: AsyncMutex<Option<String>>,
}

#[async_trait]
impl LiveVoiceToolExecutor for GatewayToolExecutor {
    async fn ask_supervisor(&self, text: String, mentions: Vec<String>) -> Result<String, String> {
        let mut tid_guard = self.thread_id.lock().await;
        if tid_guard.is_none() {
            let (resolved_tid, _) =
                resolve_gateway_thread_and_history(&self.state, &self.device_id, None, None).await;
            *tid_guard = resolved_tid;
        }
        let thread_id = tid_guard.clone().ok_or_else(|| {
            "Supervisor chat thread is unavailable; start the supervisor hub first.".to_owned()
        })?;
        drop(tid_guard);

        let prompt = if mentions.is_empty() {
            text
        } else {
            let prefix = mentions
                .iter()
                .map(|m| {
                    let trimmed = m.trim();
                    if trimmed.starts_with('@') {
                        trimmed.to_owned()
                    } else {
                        format!("@{trimmed}")
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            format!("{prefix} {text}")
        };

        let op = ChatOp::SendTurn {
            thread_id,
            input: SendTurnInput {
                prompt,
                request_id: Some(uuid::Uuid::new_v4().to_string()),
                ..Default::default()
            },
        };
        let value = crate::hub_runtime::chat_dispatch::handle(
            &self.state,
            op,
            ChatCaller::Device(self.device_id.clone()),
        )
        .await
        .map_err(|failure| format!("{}: {}", failure.code, failure.message))?;

        extract_supervisor_turn_reply(&value)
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
}

/// `GET /api/v1/voice/live/capabilities`
pub(crate) async fn http_capabilities(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, false).await {
        return response;
    }
    no_store_value(ferryx_hub::live_voice::capabilities())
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

    let (thread_id, history) = resolve_gateway_thread_and_history(
        &state,
        &device.id,
        request.thread_id.as_deref(),
        request.thread_title.as_deref(),
    )
    .await;

    let pending_decisions = if request.include_pending_decisions {
        load_gateway_pending_decisions(&state).await
    } else {
        Vec::new()
    };
    let pending_decision_count = pending_decisions.len();
    let instructions =
        build_system_instructions(request.locale.as_deref(), &history, &pending_decisions);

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
            thread_id,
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

    if let Err(message) = registry().insert_pending(
        session_id.clone(),
        device.id,
        session_config,
        thread_id.clone(),
    ) {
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
        thread_id,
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

    let (config, thread_id, stop_rx) = match registry().claim_pending(&session_id, &device.id) {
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
        thread_id: AsyncMutex::new(thread_id),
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
                None,
            )
            .expect("slot available");
        }
        assert!(reg
            .insert_pending(
                "s-overflow".into(),
                "dev-1".into(),
                dummy_config("s-overflow"),
                None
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
        let (_, _, stop_rx) = reg.claim_pending("s-0", "dev-1").expect("owner claim");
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
                dummy_config("s-replacement"),
                None
            )
            .is_ok());
    }

    #[test]
    fn thread_history_and_voice_thread_matching_work() {
        let list = json!({
            "threads": [
                { "threadId": "t-1", "title": "General" },
                { "threadId": "t-2", "title": "Car" }
            ]
        });
        assert_eq!(
            find_matching_voice_thread_id(&list, None).as_deref(),
            Some("t-2")
        );
        assert_eq!(
            find_matching_voice_thread_id(&list, Some("general")).as_deref(),
            Some("t-1")
        );

        let detail = json!({
            "turns": [
                { "role": "user", "content": "status?", "failureNote": false },
                { "role": "assistant", "content": "error note", "failureNote": true },
                { "role": "assistant", "content": "All tests green.", "failureNote": false }
            ]
        });
        let history = extract_history_from_thread_detail(&detail);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, LiveVoiceCaptionRole::User);
        assert_eq!(history[1].text, "All tests green.");
    }
}
