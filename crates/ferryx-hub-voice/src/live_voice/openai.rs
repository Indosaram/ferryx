//! Full-duplex OpenAI Realtime & Codex Realtime WebSocket adapter + OpenAI WebRTC SDP helper.
//!
//! Upsamples 16 kHz mono PCM16 LE client uplink to 24 kHz mono PCM16 LE before sending
//! `input_audio_buffer.append`, streams 24 kHz PCM16 LE deltas directly to the client, maps
//! `input_audio_buffer.speech_started` -> `BargeInAck`, and dispatches
//! `response.function_call_arguments.done` asynchronously to [`LiveVoiceToolExecutor`].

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
use super::tools::openai_tool_declarations;
use super::types::{
    LiveVoiceCaptionRole, LiveVoiceClientEvent, LiveVoiceProvider, LiveVoiceServerEvent,
    LiveVoiceState, LIVE_VOICE_IN_SAMPLE_RATE_HZ, LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
};
use super::{resample_pcm16_16k_to_24k, urlencode, LiveVoiceCredentials};

pub const DEFAULT_OPENAI_REALTIME_WS_URL: &str = "wss://api.openai.com/v1/realtime";
pub const DEFAULT_OPENAI_WEBRTC_CALLS_URL: &str = "https://api.openai.com/v1/realtime/calls";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const WEBRTC_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const WEBRTC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WEBRTC_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const CHANNEL_CAPACITY: usize = 64;

fn webrtc_http_client(endpoint: &str) -> &'static reqwest::Client {
    if crate::voice::is_loopback_http(endpoint) {
        static NO_PROXY_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        NO_PROXY_CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .timeout(WEBRTC_HTTP_TIMEOUT)
                .connect_timeout(WEBRTC_CONNECT_TIMEOUT)
                .pool_idle_timeout(WEBRTC_POOL_IDLE_TIMEOUT)
                .no_proxy()
                .build()
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "falling back to default loopback WebRTC reqwest client");
                    reqwest::Client::new()
                })
        })
    } else {
        static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .timeout(WEBRTC_HTTP_TIMEOUT)
                .connect_timeout(WEBRTC_CONNECT_TIMEOUT)
                .pool_idle_timeout(WEBRTC_POOL_IDLE_TIMEOUT)
                .build()
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "falling back to default WebRTC reqwest client");
                    reqwest::Client::new()
                })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenaiToolCallItem {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenaiParsedEvent {
    SessionReady,
    SpeechStarted,
    SpeechStopped,
    InputTranscriptDelta { item_id: String, delta: String },
    InputTranscriptDone { item_id: String, text: String },
    OutputAudioDelta(Vec<u8>),
    OutputTranscriptDelta { item_id: String, delta: String },
    OutputTranscriptDone { item_id: String, text: String },
    ResponseCreated,
    ResponseDone { failed_message: Option<String> },
    FunctionCallDone(OpenaiToolCallItem),
    Error { code: String, message: String },
    Ignore,
}

/// Builds the upstream OpenAI Realtime or Codex Realtime WebSocket URL.
pub fn build_ws_url(
    provider: LiveVoiceProvider,
    model: &str,
    ws_url_override: Option<&str>,
) -> String {
    let base = ws_url_override.unwrap_or(DEFAULT_OPENAI_REALTIME_WS_URL);
    let separator = if base.contains('?') { '&' } else { '?' };
    match provider {
        LiveVoiceProvider::Codex => {
            format!(
                "{base}{separator}intent=quicksilver&model={}",
                urlencode(model)
            )
        }
        LiveVoiceProvider::Openai | LiveVoiceProvider::Gemini => {
            format!("{base}{separator}model={}", urlencode(model))
        }
    }
}

/// Builds the `session.update` event sent right after connecting over WebSocket.
pub fn build_session_update_payload(config: &LiveVoiceSessionConfig) -> Value {
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "instructions": config.instructions,
            "output_modalities": ["audio"],
            "audio": {
                "input": {
                    "format": {
                        "type": "audio/pcm",
                        "rate": LIVE_VOICE_OUT_SAMPLE_RATE_HZ
                    },
                    "transcription": {
                        "model": "gpt-4o-mini-transcribe"
                    },
                    "turn_detection": {
                        "type": "server_vad",
                        "create_response": true,
                        "interrupt_response": true
                    }
                },
                "output": {
                    "format": {
                        "type": "audio/pcm",
                        "rate": LIVE_VOICE_OUT_SAMPLE_RATE_HZ
                    },
                    "voice": config.voice
                }
            },
            "tools": openai_tool_declarations(),
            "tool_choice": "auto"
        }
    })
}

/// Builds the `session` JSON multipart field for `POST /v1/realtime/calls` WebRTC SDP exchange.
pub fn build_webrtc_session_config(model: &str, voice: &str, instructions: &str) -> Value {
    json!({
        "type": "realtime",
        "model": model,
        "instructions": instructions,
        "output_modalities": ["audio"],
        "audio": {
            "input": {
                "transcription": {
                    "model": "gpt-4o-mini-transcribe"
                },
                "turn_detection": {
                    "type": "server_vad",
                    "create_response": true,
                    "interrupt_response": true
                }
            },
            "output": {
                "voice": voice
            }
        },
        "tools": openai_tool_declarations(),
        "tool_choice": "auto"
    })
}

/// Server-side WebRTC SDP negotiation against `POST https://api.openai.com/v1/realtime/calls`.
/// Keeps `OPENAI_API_KEY` strictly on the host while returning the SDP answer to the client.
pub async fn negotiate_openai_webrtc(
    api_key: &str,
    model: &str,
    voice: &str,
    instructions: &str,
    sdp_offer: &str,
) -> Result<String, String> {
    negotiate_openai_webrtc_at(
        DEFAULT_OPENAI_WEBRTC_CALLS_URL,
        api_key,
        model,
        voice,
        instructions,
        sdp_offer,
    )
    .await
}

/// Endpoint-configurable variant of [`negotiate_openai_webrtc`] for loopback mock server tests.
pub async fn negotiate_openai_webrtc_at(
    endpoint: &str,
    api_key: &str,
    model: &str,
    voice: &str,
    instructions: &str,
    sdp_offer: &str,
) -> Result<String, String> {
    let sdp_offer = sdp_offer.trim();
    if sdp_offer.is_empty() {
        return Err("WebRTC SDP offer must not be empty".to_owned());
    }
    let session_json = build_webrtc_session_config(model, voice, instructions).to_string();
    let sdp_part = reqwest::multipart::Part::text(sdp_offer.to_owned())
        .mime_str("application/sdp")
        .map_err(|error| format!("failed to build WebRTC sdp part: {error}"))?;
    let session_part = reqwest::multipart::Part::text(session_json)
        .mime_str("application/json")
        .map_err(|error| format!("failed to build WebRTC session part: {error}"))?;
    let form = reqwest::multipart::Form::new()
        .part("sdp", sdp_part)
        .part("session", session_part);

    let client = webrtc_http_client(endpoint);

    let response = client
        .post(endpoint)
        .bearer_auth(api_key)
        .multipart(form)
        .send()
        .await
        .map_err(|error| format!("OpenAI WebRTC call negotiation failed: {error}"))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("failed to read OpenAI WebRTC answer ({status}): {error}"))?;

    if !status.is_success() {
        let preview: String = body.chars().take(300).collect();
        return Err(format!(
            "OpenAI WebRTC negotiation failed ({status}): {}",
            preview.trim()
        ));
    }

    let answer = body.trim();
    if answer.is_empty() {
        return Err("OpenAI WebRTC negotiation returned an empty SDP answer".to_owned());
    }
    Ok(answer.to_owned())
}

/// Pure parser for one decoded JSON message from OpenAI / Codex Realtime.
pub fn parse_openai_event(event: &Value) -> OpenaiParsedEvent {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match event_type {
        "session.created" | "session.updated" => OpenaiParsedEvent::SessionReady,
        "input_audio_buffer.speech_started" => OpenaiParsedEvent::SpeechStarted,
        "input_audio_buffer.speech_stopped" => OpenaiParsedEvent::SpeechStopped,
        "conversation.item.input_audio_transcription.delta" => {
            let delta = event
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if delta.is_empty() {
                return OpenaiParsedEvent::Ignore;
            }
            let item_id = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("openai-user")
                .to_owned();
            OpenaiParsedEvent::InputTranscriptDelta {
                item_id,
                delta: delta.to_owned(),
            }
        }
        "conversation.item.input_audio_transcription.completed" => {
            let text = event
                .get("transcript")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if text.is_empty() {
                return OpenaiParsedEvent::Ignore;
            }
            let item_id = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("openai-user")
                .to_owned();
            OpenaiParsedEvent::InputTranscriptDone {
                item_id,
                text: text.to_owned(),
            }
        }
        "response.created" => OpenaiParsedEvent::ResponseCreated,
        "response.output_audio.delta" | "response.audio.delta" => event
            .get("delta")
            .and_then(Value::as_str)
            .and_then(|b64| STANDARD.decode(b64).ok())
            .filter(|bytes| !bytes.is_empty())
            .map(OpenaiParsedEvent::OutputAudioDelta)
            .unwrap_or(OpenaiParsedEvent::Ignore),
        "response.output_audio_transcript.delta" | "response.audio_transcript.delta" => {
            let delta = event
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if delta.is_empty() {
                return OpenaiParsedEvent::Ignore;
            }
            let item_id = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("openai-assistant")
                .to_owned();
            OpenaiParsedEvent::OutputTranscriptDelta {
                item_id,
                delta: delta.to_owned(),
            }
        }
        "response.output_audio_transcript.done" | "response.audio_transcript.done" => {
            let text = event
                .get("transcript")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if text.is_empty() {
                return OpenaiParsedEvent::Ignore;
            }
            let item_id = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("openai-assistant")
                .to_owned();
            OpenaiParsedEvent::OutputTranscriptDone {
                item_id,
                text: text.to_owned(),
            }
        }
        "response.function_call_arguments.done" => {
            let Some(name) = event.get("name").and_then(Value::as_str) else {
                return OpenaiParsedEvent::Ignore;
            };
            let call_id = event
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let arguments = event.get("arguments").cloned().unwrap_or_else(|| json!({}));
            OpenaiParsedEvent::FunctionCallDone(OpenaiToolCallItem {
                call_id,
                name: name.to_owned(),
                arguments,
            })
        }
        "response.done" => {
            let failed_message = match event.pointer("/response/status").and_then(Value::as_str) {
                Some("failed") => Some(
                    event
                        .pointer("/response/status_details/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("the realtime response failed")
                        .to_owned(),
                ),
                _ => None,
            };
            OpenaiParsedEvent::ResponseDone { failed_message }
        }
        "error" => {
            let code = event
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("OPENAI_REALTIME_ERROR");
            // Benign race when client barges in right as a response completes.
            if code == "response_cancel_not_active" {
                return OpenaiParsedEvent::Ignore;
            }
            let message = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the realtime session reported an error")
                .to_owned();
            OpenaiParsedEvent::Error {
                code: code.to_owned(),
                message,
            }
        }
        _ => OpenaiParsedEvent::Ignore,
    }
}

struct CompletedToolCall {
    call_id: String,
    response: Value,
    end_call_reason: Option<String>,
}

/// Opens a full-duplex OpenAI Realtime or Codex Realtime WebSocket session and spawns its pump.
pub async fn start_session(
    config: LiveVoiceSessionConfig,
    executor: Arc<dyn LiveVoiceToolExecutor>,
) -> Result<LiveVoiceUpstream, String> {
    let url = build_ws_url(
        config.provider,
        &config.model,
        config.ws_url_override.as_deref(),
    );
    let mut request = url
        .into_client_request()
        .map_err(|error| format!("invalid OpenAI Realtime WebSocket URL: {error}"))?;
    let headers = request.headers_mut();

    match (&config.provider, &config.credentials) {
        (LiveVoiceProvider::Openai, LiveVoiceCredentials::OpenaiApiKey(api_key)) => {
            let bearer = HeaderValue::from_str(&format!("Bearer {api_key}"))
                .map_err(|_| "OpenAI API key contains invalid HTTP header characters".to_owned())?;
            headers.insert("authorization", bearer);
        }
        (
            LiveVoiceProvider::Codex,
            LiveVoiceCredentials::CodexOAuth {
                access_token,
                account_id,
            },
        ) => {
            let bearer =
                HeaderValue::from_str(&format!("Bearer {access_token}")).map_err(|_| {
                    "Codex OAuth token contains invalid HTTP header characters".to_owned()
                })?;
            headers.insert("authorization", bearer);
            if let Some(account) = account_id.as_deref() {
                if let Ok(value) = HeaderValue::from_str(account) {
                    headers.insert("chatgpt-account-id", value);
                }
            }
            headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
        }
        _ => {
            return Err(format!(
                "credential mismatch for provider `{}`",
                config.provider.as_str()
            ));
        }
    }

    let (mut socket, _) =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request))
            .await
            .map_err(|_| "connecting to OpenAI Realtime timed out".to_owned())?
            .map_err(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    let status = response.status().as_u16();
                    if status == 401 || status == 403 {
                        match config.provider {
                    LiveVoiceProvider::Codex => {
                        "Codex sign-in was rejected by OpenAI Realtime; run `codex login` again"
                            .to_owned()
                    }
                    _ => "OpenAI Realtime rejected the API key; check OPENAI_API_KEY".to_owned(),
                }
                    } else {
                        format!("OpenAI Realtime refused the connection (HTTP {status})")
                    }
                }
                other => format!("OpenAI Realtime connection failed: {other}"),
            })?;

    let update = build_session_update_payload(&config);
    socket
        .send(Message::text(update.to_string()))
        .await
        .map_err(|error| format!("failed to send realtime session.update: {error}"))?;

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
        let mut response_active = false;
        let mut in_flight_tools: usize = 0;
        let close_reason: Option<String>;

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
                    in_flight_tools = in_flight_tools.saturating_sub(1);
                    let output_item = json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "function_call_output",
                            "call_id": done.call_id,
                            "output": done.response.to_string()
                        }
                    });
                    if let Err(error) = socket.send(Message::text(output_item.to_string())).await {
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
                    let create_response = json!({ "type": "response.create" });
                    if let Err(error) = socket.send(Message::text(create_response.to_string())).await {
                        let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                            code: "UPSTREAM_SEND_FAILED".to_owned(),
                            message: error.to_string(),
                        }).await;
                        close_reason = Some("upstream_send_failed".to_owned());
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
                                let item = json!({
                                    "type": "conversation.item.create",
                                    "item": {
                                        "type": "message",
                                        "role": "user",
                                        "content": [{ "type": "input_text", "text": trimmed }]
                                    }
                                });
                                let create = json!({ "type": "response.create" });
                                if let Err(error) = socket.send(Message::text(item.to_string())).await {
                                    let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                                        code: "UPSTREAM_SEND_FAILED".to_owned(),
                                        message: error.to_string(),
                                    }).await;
                                    close_reason = Some("upstream_send_failed".to_owned());
                                    break;
                                }
                                if let Err(error) = socket.send(Message::text(create.to_string())).await {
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
                            if response_active {
                                let cancel = json!({ "type": "response.cancel" });
                                let _ = socket.send(Message::text(cancel.to_string())).await;
                                response_active = false;
                            }
                            speaking = false;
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
                    let Some(pcm_16k) = pcm_chunk else {
                        close_reason = Some("client_disconnected".to_owned());
                        let _ = socket.close(None).await;
                        break;
                    };
                    if pcm_16k.is_empty() {
                        continue;
                    }
                    let pcm_24k = resample_pcm16_16k_to_24k(&pcm_16k);
                    if pcm_24k.is_empty() {
                        continue;
                    }
                    let append = json!({
                        "type": "input_audio_buffer.append",
                        "audio": STANDARD.encode(&pcm_24k)
                    });
                    if let Err(error) = socket.send(Message::text(append.to_string())).await {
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

                    let payload = match frame {
                        Message::Text(text) => text.to_string(),
                        Message::Ping(data) => {
                            let _ = socket.send(Message::Pong(data)).await;
                            continue;
                        }
                        Message::Close(_) => {
                            close_reason = Some("upstream_closed".to_owned());
                            break;
                        }
                        _ => continue,
                    };

                    let Ok(value) = serde_json::from_str::<Value>(&payload) else {
                        continue;
                    };

                    match parse_openai_event(&value) {
                        OpenaiParsedEvent::SessionReady => {
                            if !ready_emitted {
                                ready_emitted = true;
                                let _ = server_event_tx.send(LiveVoiceServerEvent::Ready {
                                    session_id: config.session_id.clone(),
                                    provider: config.provider,
                                    sample_rate_in_hz: LIVE_VOICE_IN_SAMPLE_RATE_HZ,
                                    sample_rate_out_hz: LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
                                    pending_decision_count: config.pending_decision_count,
                                }).await;
                                let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                    state: LiveVoiceState::Listening,
                                }).await;
                            }
                        }
                        OpenaiParsedEvent::SpeechStarted => {
                            speaking = false;
                            let _ = server_event_tx.send(LiveVoiceServerEvent::BargeInAck).await;
                            let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                state: LiveVoiceState::Listening,
                            }).await;
                        }
                        OpenaiParsedEvent::SpeechStopped => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                state: LiveVoiceState::Thinking,
                            }).await;
                        }
                        OpenaiParsedEvent::InputTranscriptDelta { item_id, delta } => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::CaptionDelta {
                                role: LiveVoiceCaptionRole::User,
                                item_id,
                                delta,
                            }).await;
                        }
                        OpenaiParsedEvent::InputTranscriptDone { item_id, text } => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::CaptionDone {
                                role: LiveVoiceCaptionRole::User,
                                item_id,
                                text,
                            }).await;
                        }
                        OpenaiParsedEvent::ResponseCreated => {
                            response_active = true;
                        }
                        OpenaiParsedEvent::OutputAudioDelta(bytes) => {
                            response_active = true;
                            if !speaking {
                                speaking = true;
                                let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                    state: LiveVoiceState::Speaking,
                                }).await;
                            }
                            if pcm_out_tx.send(bytes).await.is_err() {
                                close_reason = Some("client_disconnected".to_owned());
                                let _ = socket.close(None).await;
                                break;
                            }
                        }
                        OpenaiParsedEvent::OutputTranscriptDelta { item_id, delta } => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::CaptionDelta {
                                role: LiveVoiceCaptionRole::Assistant,
                                item_id,
                                delta,
                            }).await;
                        }
                        OpenaiParsedEvent::OutputTranscriptDone { item_id, text } => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::CaptionDone {
                                role: LiveVoiceCaptionRole::Assistant,
                                item_id,
                                text,
                            }).await;
                        }
                        OpenaiParsedEvent::FunctionCallDone(call) => {
                            in_flight_tools += 1;
                            let exec = Arc::clone(&executor);
                            let event_tx = server_event_tx.clone();
                            let done_tx = tool_tx.clone();
                            crate::running_bot::spawn(async move {
                                let (response, end_call_reason) = execute_tool_call(
                                    &call.name,
                                    &call.arguments,
                                    &exec,
                                    &event_tx,
                                )
                                .await;
                                let _ = done_tx
                                    .send(CompletedToolCall {
                                        call_id: call.call_id,
                                        response,
                                        end_call_reason,
                                    })
                                    .await;
                            });
                        }
                        OpenaiParsedEvent::ResponseDone { failed_message } => {
                            response_active = false;
                            speaking = false;
                            if let Some(message) = failed_message {
                                let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                                    code: "UPSTREAM_RESPONSE_FAILED".to_owned(),
                                    message,
                                }).await;
                            }
                            if in_flight_tools == 0 {
                                let _ = server_event_tx.send(LiveVoiceServerEvent::StateChanged {
                                    state: LiveVoiceState::Listening,
                                }).await;
                            }
                        }
                        OpenaiParsedEvent::Error { code, message } => {
                            let _ = server_event_tx.send(LiveVoiceServerEvent::Error {
                                code,
                                message,
                            }).await;
                        }
                        OpenaiParsedEvent::Ignore => {}
                    }
                }
            }
        }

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
