//! Full-duplex Gemini Live WebSocket adapter (`BidiGenerateContent`).
//!
//! Speaks 16 kHz mono PCM16 LE uplink (`audio/pcm;rate=16000`), receives 24 kHz mono PCM16 LE
//! downlink, maps `inputTranscription`/`outputTranscription`, `interrupted` -> `BargeInAck`,
//! and dispatches `toolCall` asynchronously to [`LiveVoiceToolExecutor`].

use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};

use super::session::{
    execute_tool_call, LiveVoiceSessionConfig, LiveVoiceToolExecutor, LiveVoiceUpstream,
};
use super::tools::gemini_tool_declarations;
use super::types::{
    LiveVoiceCaptionRole, LiveVoiceClientEvent, LiveVoiceProvider, LiveVoiceServerEvent,
    LiveVoiceState, LIVE_VOICE_IN_SAMPLE_RATE_HZ, LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
};
use super::LiveVoiceCredentials;

pub const DEFAULT_GEMINI_LIVE_WS_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GeminiToolCallItem {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GeminiParsedEvent {
    SetupComplete,
    AudioPcm(Vec<u8>),
    InputTranscriptDelta(String),
    OutputTranscriptDelta(String),
    Interrupted,
    TurnComplete,
    ToolCall(GeminiToolCallItem),
    GoAway(String),
    Error(String),
}

fn qualify_model_name(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.starts_with("models/") {
        trimmed.to_owned()
    } else {
        format!("models/{trimmed}")
    }
}

/// Builds the initial `setup` frame sent right after connecting to Gemini Live.
pub(crate) fn build_setup_payload(config: &LiveVoiceSessionConfig) -> Value {
    json!({
        "setup": {
            "model": qualify_model_name(&config.model),
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "speechConfig": {
                    "voiceConfig": {
                        "prebuiltVoiceConfig": {
                            "voiceName": config.voice
                        }
                    }
                }
            },
            "systemInstruction": {
                "parts": [{ "text": config.instructions }]
            },
            "tools": gemini_tool_declarations(),
            "inputAudioTranscription": {},
            "outputAudioTranscription": {}
        }
    })
}

pub(crate) fn build_audio_input_payload(pcm16_16k: &[u8]) -> Value {
    json!({
        "realtimeInput": {
            "audio": {
                "mimeType": format!("audio/pcm;rate={LIVE_VOICE_IN_SAMPLE_RATE_HZ}"),
                "data": STANDARD.encode(pcm16_16k)
            }
        }
    })
}

pub(crate) fn build_typed_text_payload(text: &str) -> Value {
    json!({
        "clientContent": {
            "turns": [
                {
                    "role": "user",
                    "parts": [{ "text": text }]
                }
            ],
            "turnComplete": true
        }
    })
}

pub(crate) fn build_tool_response_payload(id: &str, name: &str, response: Value) -> Value {
    json!({
        "toolResponse": {
            "functionResponses": [
                {
                    "id": id,
                    "name": name,
                    "response": response
                }
            ]
        }
    })
}

/// Pure parser for one decoded JSON message from Gemini Live.
pub(crate) fn parse_gemini_event(value: &Value) -> Vec<GeminiParsedEvent> {
    let mut events = Vec::new();

    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Gemini Live reported an error")
            .to_owned();
        events.push(GeminiParsedEvent::Error(message));
        return events;
    }

    if value.get("setupComplete").is_some() {
        events.push(GeminiParsedEvent::SetupComplete);
    }

    if let Some(server_content) = value.get("serverContent") {
        if server_content
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            events.push(GeminiParsedEvent::Interrupted);
        }

        if let Some(text) = server_content
            .pointer("/inputTranscription/text")
            .or_else(|| server_content.pointer("/inputAudioTranscription/text"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            events.push(GeminiParsedEvent::InputTranscriptDelta(text.to_owned()));
        }

        if let Some(text) = server_content
            .pointer("/outputTranscription/text")
            .or_else(|| server_content.pointer("/outputAudioTranscription/text"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            events.push(GeminiParsedEvent::OutputTranscriptDelta(text.to_owned()));
        }

        if let Some(parts) = server_content
            .pointer("/modelTurn/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if let Some(inline) = part.get("inlineData") {
                    let mime = inline
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if mime.starts_with("audio/pcm") {
                        if let Some(b64) = inline.get("data").and_then(Value::as_str) {
                            if let Ok(bytes) = STANDARD.decode(b64) {
                                if !bytes.is_empty() {
                                    events.push(GeminiParsedEvent::AudioPcm(bytes));
                                }
                            }
                        }
                    }
                }
            }
        }

        let turn_done = server_content
            .get("turnComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || server_content
                .get("generationComplete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if turn_done {
            events.push(GeminiParsedEvent::TurnComplete);
        }
    }

    if let Some(calls) = value
        .pointer("/toolCall/functionCalls")
        .and_then(Value::as_array)
    {
        for call in calls {
            let Some(name) = call.get("name").and_then(Value::as_str) else {
                continue;
            };
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            events.push(GeminiParsedEvent::ToolCall(GeminiToolCallItem {
                id,
                name: name.to_owned(),
                args,
            }));
        }
    }

    if let Some(go_away) = value.get("goAway") {
        let time_left = go_away
            .get("timeLeft")
            .and_then(Value::as_str)
            .unwrap_or("soon");
        events.push(GeminiParsedEvent::GoAway(format!(
            "upstream_go_away:{time_left}"
        )));
    }

    events
}

struct CompletedToolCall {
    id: String,
    name: String,
    response: Value,
    end_call_reason: Option<String>,
}

/// Opens a full-duplex Gemini Live WebSocket session and spawns its pump task.
pub(crate) async fn start_session(
    config: LiveVoiceSessionConfig,
    executor: Arc<dyn LiveVoiceToolExecutor>,
) -> Result<LiveVoiceUpstream, String> {
    let api_key = match &config.credentials {
        LiveVoiceCredentials::GeminiApiKey(key) => key.as_str(),
        _ => return Err("Gemini live session requires Gemini API key credentials".to_owned()),
    };

    let ws_url = config
        .ws_url_override
        .as_deref()
        .unwrap_or(DEFAULT_GEMINI_LIVE_WS_URL);
    let mut request = ws_url
        .into_client_request()
        .map_err(|error| format!("invalid Gemini Live WebSocket URL: {error}"))?;
    let key_header = HeaderValue::from_str(api_key)
        .map_err(|_| "Gemini API key contains invalid HTTP header characters".to_owned())?;
    request.headers_mut().insert("x-goog-api-key", key_header);

    let (mut socket, _) =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request))
            .await
            .map_err(|_| "connecting to Gemini Live timed out".to_owned())?
            .map_err(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    let status = response.status().as_u16();
                    if status == 401 || status == 403 {
                        "Gemini Live rejected the API key; check GEMINI_API_KEY".to_owned()
                    } else {
                        format!("Gemini Live refused the connection (HTTP {status})")
                    }
                }
                other => format!("Gemini Live connection failed: {other}"),
            })?;

    let setup = build_setup_payload(&config);
    socket
        .send(Message::text(setup.to_string()))
        .await
        .map_err(|error| format!("failed to send Gemini Live setup: {error}"))?;

    let (pcm_in_tx, mut pcm_in_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
    let (client_event_tx, mut client_event_rx) =
        mpsc::channel::<LiveVoiceClientEvent>(CHANNEL_CAPACITY);
    let (pcm_out_tx, pcm_out_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
    let (server_event_tx, server_event_rx) =
        mpsc::channel::<LiveVoiceServerEvent>(CHANNEL_CAPACITY);
    let (cancel_tx, mut cancel_rx) = watch::channel(false);

    let task = crate::running_bot::spawn(async move {
        let (tool_tx, mut tool_rx) = mpsc::channel::<CompletedToolCall>(16);
        let mut ready_emitted = false;
        let mut speaking = false;
        let mut user_item_seq: u64 = 0;
        let mut assistant_item_seq: u64 = 0;
        let mut active_user_item: Option<(String, String)> = None;
        let mut active_assistant_item: Option<(String, String)> = None;
        let mut close_reason: Option<String> = None;

        loop {
            tokio::select! {
                biased;

                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        close_reason = Some("cancelled".to_owned());
                        let _ = socket.close(None).await;
                        break;
                    }
                }

                Some(done) = tool_rx.recv() => {
                    let payload = build_tool_response_payload(&done.id, &done.name, done.response);
                    if let Err(error) = socket.send(Message::text(payload.to_string())).await {
                        let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                            code: "UPSTREAM_SEND_FAILED".to_owned(),
                            message: error.to_string(),
                        }).await;
                        close_reason = Some("upstream_send_failed".to_owned());
                        break;
                    }
                    if let Some(reason) = done.end_call_reason {
                        close_reason = Some(reason);
                        let _ = socket.close(None).await;
                        break;
                    }
                }

                client_event = client_event_rx.recv() => {
                    let Some(event) = client_event else {
                        close_reason = Some("client_disconnected".to_owned());
                        let _ = socket.close(None).await;
                        break;
                    };
                    match event {
                        LiveVoiceClientEvent::TypedText { text } => {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                let payload = build_typed_text_payload(trimmed);
                                if let Err(error) = socket.send(Message::text(payload.to_string())).await {
                                    let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                                        code: "UPSTREAM_SEND_FAILED".to_owned(),
                                        message: error.to_string(),
                                    }).await;
                                    close_reason = Some("upstream_send_failed".to_owned());
                                    break;
                                }
                                let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                    state: LiveVoiceState::Thinking,
                                }).await;
                            }
                        }
                        LiveVoiceClientEvent::BargeIn => {
                            speaking = false;
                            flush_caption(&mut active_assistant_item, LiveVoiceCaptionRole::Assistant, &server_event_tx).await;
                            let _ = server_event_tx.send(LiveVoiceServerEvent::BargeInAck).await;
                            let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                state: LiveVoiceState::Listening,
                            }).await;
                        }
                        LiveVoiceClientEvent::Stop { reason } => {
                            close_reason = Some(reason.unwrap_or_else(|| "client_stopped".to_owned()));
                            let _ = socket.close(None).await;
                            break;
                        }
                    }
                }

                pcm_chunk = pcm_in_rx.recv() => {
                    let Some(pcm) = pcm_chunk else {
                        close_reason = Some("client_disconnected".to_owned());
                        let _ = socket.close(None).await;
                        break;
                    };
                    if pcm.is_empty() {
                        continue;
                    }
                    let payload = build_audio_input_payload(&pcm);
                    if let Err(error) = socket.send(Message::text(payload.to_string())).await {
                        let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                            code: "UPSTREAM_SEND_FAILED".to_owned(),
                            message: error.to_string(),
                        }).await;
                        close_reason = Some("upstream_send_failed".to_owned());
                        break;
                    }
                }

                upstream_frame = socket.next() => {
                    let Some(frame) = upstream_frame else {
                        close_reason = Some("upstream_closed".to_owned());
                        break;
                    };
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(error) => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                                code: "UPSTREAM_STREAM_ERROR".to_owned(),
                                message: error.to_string(),
                            }).await;
                            close_reason = Some("upstream_error".to_owned());
                            break;
                        }
                    };

                    let parsed_value = match frame {
                        Message::Text(text) => serde_json::from_str::<Value>(text.as_str()).ok(),
                        // Gemini Live BidiGenerateContent often wraps JSON replies in Binary frames.
                        Message::Binary(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
                        Message::Ping(payload) => {
                            let _ = socket.send(Message::Pong(payload)).await;
                            continue;
                        }
                        Message::Close(_) => {
                            close_reason = Some("upstream_closed".to_owned());
                            break;
                        }
                        _ => continue,
                    };

                    let Some(value) = parsed_value else {
                        continue;
                    };

                    let mut should_break = false;
                    for parsed in parse_gemini_event(&value) {
                        match parsed {
                            GeminiParsedEvent::SetupComplete => {
                                if !ready_emitted {
                                    ready_emitted = true;
                                    let _ = server_event_tx.send(LiveVoiceServerEvent::Ready {
                                        session_id: config.session_id.clone(),
                                        provider: LiveVoiceProvider::Gemini,
                                        sample_rate_in_hz: LIVE_VOICE_IN_SAMPLE_RATE_HZ,
                                        sample_rate_out_hz: LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
                                        pending_decision_count: config.pending_decision_count,
                                    }).await;
                                    let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                        state: LiveVoiceState::Listening,
                                    }).await;
                                }
                            }
                            GeminiParsedEvent::Interrupted => {
                                speaking = false;
                                flush_caption(&mut active_assistant_item, LiveVoiceCaptionRole::Assistant, &server_event_tx).await;
                                let _ = server_event_tx.send(LiveVoiceServerEvent::BargeInAck).await;
                                let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                    state: LiveVoiceState::Listening,
                                }).await;
                            }
                            GeminiParsedEvent::InputTranscriptDelta(delta) => {
                                let (item_id, acc) = active_user_item.get_or_insert_with(|| {
                                    user_item_seq += 1;
                                    (format!("gemini-u-{user_item_seq}"), String::new())
                                });
                                acc.push_str(&delta);
                                let _ = server_event_tx.send(LiveVoiceServerEvent::CaptionDelta {
                                    role: LiveVoiceCaptionRole::User,
                                    item_id: item_id.clone(),
                                    delta,
                                }).await;
                            }
                            GeminiParsedEvent::OutputTranscriptDelta(delta) => {
                                flush_caption(&mut active_user_item, LiveVoiceCaptionRole::User, &server_event_tx).await;
                                let (item_id, acc) = active_assistant_item.get_or_insert_with(|| {
                                    assistant_item_seq += 1;
                                    (format!("gemini-a-{assistant_item_seq}"), String::new())
                                });
                                acc.push_str(&delta);
                                let _ = server_event_tx.send(LiveVoiceServerEvent::CaptionDelta {
                                    role: LiveVoiceCaptionRole::Assistant,
                                    item_id: item_id.clone(),
                                    delta,
                                }).await;
                            }
                            GeminiParsedEvent::AudioPcm(bytes) => {
                                flush_caption(&mut active_user_item, LiveVoiceCaptionRole::User, &server_event_tx).await;
                                if !speaking {
                                    speaking = true;
                                    let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                        state: LiveVoiceState::Speaking,
                                    }).await;
                                }
                                if pcm_out_tx.send(bytes).await.is_err() {
                                    close_reason = Some("client_disconnected".to_owned());
                                    should_break = true;
                                    break;
                                }
                            }
                            GeminiParsedEvent::TurnComplete => {
                                speaking = false;
                                flush_caption(&mut active_user_item, LiveVoiceCaptionRole::User, &server_event_tx).await;
                                flush_caption(&mut active_assistant_item, LiveVoiceCaptionRole::Assistant, &server_event_tx).await;
                                let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                    state: LiveVoiceState::Listening,
                                }).await;
                            }
                            GeminiParsedEvent::ToolCall(call) => {
                                flush_caption(&mut active_user_item, LiveVoiceCaptionRole::User, &server_event_tx).await;
                                let exec = Arc::clone(&executor);
                                let event_tx = server_event_tx.clone();
                                let done_tx = tool_tx.clone();
                                crate::running_bot::spawn(async move {
                                    let (response, end_call_reason) = execute_tool_call(
                                        &call.name,
                                        &call.args,
                                        &exec,
                                        &event_tx,
                                    )
                                    .await;
                                    let _ = done_tx
                                        .send(CompletedToolCall {
                                            id: call.id,
                                            name: call.name,
                                            response,
                                            end_call_reason,
                                        })
                                        .await;
                                });
                            }
                            GeminiParsedEvent::GoAway(reason) => {
                                close_reason = Some(reason);
                                should_break = true;
                                break;
                            }
                            GeminiParsedEvent::Error(message) => {
                                let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                                    code: "GEMINI_LIVE_ERROR".to_owned(),
                                    message,
                                }).await;
                            }
                        }
                    }
                    if should_break {
                        let _ = socket.close(None).await;
                        break;
                    }
                }
            }
        }

        flush_caption(
            &mut active_user_item,
            LiveVoiceCaptionRole::User,
            &server_event_tx,
        )
        .await;
        flush_caption(
            &mut active_assistant_item,
            LiveVoiceCaptionRole::Assistant,
            &server_event_tx,
        )
        .await;
        let _ = server_event_tx
            .send(LiveVoiceServerEvent::Closed {
                reason: close_reason.unwrap_or_else(|| "closed".to_owned()),
            })
            .await;
    });

    Ok(LiveVoiceUpstream::new(
        pcm_in_tx,
        client_event_tx,
        pcm_out_rx,
        server_event_rx,
        cancel_tx,
        task,
    ))
}

async fn flush_caption(
    slot: &mut Option<(String, String)>,
    role: LiveVoiceCaptionRole,
    event_tx: &mpsc::Sender<LiveVoiceServerEvent>,
) {
    if let Some((item_id, text)) = slot.take() {
        let trimmed = text.trim().to_owned();
        if !trimmed.is_empty() {
            let _ = event_tx
                .send(LiveVoiceServerEvent::CaptionDone {
                    role,
                    item_id,
                    text: trimmed,
                })
                .await;
        }
    }
}
