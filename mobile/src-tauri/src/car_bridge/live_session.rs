//! Full-duplex Live Voice V2 session registry and WebSocket audio/event pump.
//!
//! Works over both Direct (`wss://`) and Account (Noise IK E2EE `secure_byte_stream`) transports.
//! Uses a shared multi-threaded Tokio runtime (`OnceLock<Runtime>`) so C FFI (iOS CarPlay) and
//! JNI (Android Auto) callers can run sessions even when Tauri's runtime is not started.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use hyper::Method;
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use super::credentials::CarStore;
use super::transport::{encode_path_segment, CarTransport};
use super::{CarError, CarErrorCode};

const LIVE_SESSIONS_PATH: &str = "/api/v1/voice/live/sessions";
const MAX_PCM_FRAME_BYTES: usize = 64 * 1024;
const OUTBOUND_QUEUE_CAP: usize = 128;

static CAR_RUNTIME: OnceLock<Runtime> = OnceLock::new();
static LIVE_SESSIONS: OnceLock<Mutex<HashMap<String, ActiveLiveSession>>> = OnceLock::new();

/// Process-wide Tokio runtime shared by C FFI, JNI, and Live Voice background pumps.
pub fn car_runtime() -> &'static Runtime {
    CAR_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("ferryx-car-rt")
            .build()
            .expect("failed to initialize Ferryx car bridge Tokio runtime")
    })
}

fn sessions() -> &'static Mutex<HashMap<String, ActiveLiveSession>> {
    LIVE_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn default_true() -> bool {
    true
}

/// Request payload for starting a Live Voice V2 session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarLiveStartRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default = "default_true")]
    pub include_pending_decisions: bool,
}

impl Default for CarLiveStartRequest {
    fn default() -> Self {
        Self {
            provider: None,
            thread_id: None,
            thread_title: None,
            voice: None,
            model: None,
            locale: None,
            include_pending_decisions: true,
        }
    }
}

/// Wire body sent to `POST /api/v1/voice/live/sessions` (matches frozen `LiveVoiceSessionStartRequest`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireLiveStartPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'a str>,
    transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    voice: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locale: Option<&'a str>,
    include_pending_decisions: bool,
}

/// Response returned by `POST /api/v1/voice/live/sessions` (matches frozen `LiveVoiceSessionStartResponse`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarLiveStartResponse {
    pub session_id: String,
    pub provider: String,
    pub transport: String,
    pub model: String,
    pub voice: String,
    pub sample_rate_in_hz: u32,
    pub sample_rate_out_hz: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub pending_decision_count: usize,
}

enum LiveOutbound {
    Pcm(Vec<u8>),
    JsonText(String),
    Stop,
}

struct ActiveLiveSession {
    tx: mpsc::Sender<LiveOutbound>,
    muted: Arc<AtomicBool>,
    reader_handle: JoinHandle<()>,
    writer_handle: JoinHandle<()>,
}

fn parse_standby_holder(body: &[u8]) -> Option<(Option<String>, Option<String>)> {
    let val: serde_json::Value = serde_json::from_slice(body).ok()?;
    let err = val.get("error").unwrap_or(&val);
    if err.get("code").and_then(|c| c.as_str()) != Some("SUPERVISOR_STANDBY") {
        return None;
    }
    let details = err.get("details");
    let holder_id = details
        .and_then(|d| d.get("holderMachineId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let holder_label = details
        .and_then(|d| d.get("holderLabel"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((holder_id, holder_label))
}

async fn create_live_session_http(
    transport: &CarTransport,
    body: &[u8],
) -> Result<CarLiveStartResponse, CarError> {
    let resp = transport
        .http_request(Method::POST, LIVE_SESSIONS_PATH, Some(body.to_vec()))
        .await?;
    if (200..300).contains(&resp.status) {
        let parsed: CarLiveStartResponse = serde_json::from_slice(&resp.body)
            .map_err(|_| CarError::bad_reply(resp.status, "Invalid Live Voice start response"))?;
        if parsed.session_id.trim().is_empty() {
            return Err(CarError::bad_reply(
                resp.status,
                "Live Voice start response missing sessionId",
            ));
        }
        return Ok(parsed);
    }
    if let Some((holder_id, holder_label)) = parse_standby_holder(&resp.body) {
        return Err(CarError::standby(holder_id, holder_label));
    }
    match resp.status {
        401 | 403 => Err(CarError::not_permitted(
            "Not permitted to start a Live Voice session.",
        )),
        404 | 501 | 503 => Err(CarError::new(
            CarErrorCode::LiveUnavailable,
            "Live Voice is not configured or unavailable on this computer.",
        )),
        status => Err(CarError::bad_reply(
            status,
            format!("Live Voice session start failed ({status})"),
        )),
    }
}

/// Starts a Live Voice V2 session over `CarTransport`, opens its PCM/JSON WebSocket, and spawns
/// full-duplex pump tasks delivering incoming JSON events to `on_event` and 24 kHz PCM16 audio
/// chunks to `on_pcm`.
pub async fn start_live<FEvent, FPcm>(
    store: CarStore,
    req: CarLiveStartRequest,
    on_event: FEvent,
    on_pcm: FPcm,
) -> Result<CarLiveStartResponse, CarError>
where
    FEvent: Fn(&str) + Send + Sync + 'static,
    FPcm: Fn(&[u8]) + Send + Sync + 'static,
{
    let initial_transport = CarTransport::from_store_async(store).await?;
    let thread_title = req
        .thread_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(Some("Car"));
    let payload = WireLiveStartPayload {
        provider: req
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        transport: "pcm_ws",
        thread_id: req
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        thread_title,
        voice: req
            .voice
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        model: req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        locale: req
            .locale
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        include_pending_decisions: req.include_pending_decisions,
    };
    let body = serde_json::to_vec(&payload)
        .map_err(|_| CarError::invalid_request("failed to serialize Live Voice start request"))?;

    let (transport, started) = match create_live_session_http(&initial_transport, &body).await {
        Ok(started) => (initial_transport, started),
        Err(err) if err.code == CarErrorCode::Standby => {
            let Some(holder_id) = err.holder_machine_id.as_deref() else {
                return Err(err);
            };
            let Some(holder_transport) = initial_transport.retarget_holder(holder_id) else {
                return Err(err);
            };
            let started = create_live_session_http(&holder_transport, &body).await?;
            (holder_transport, started)
        }
        Err(err) => return Err(err),
    };

    let ws_path = format!(
        "/api/v1/voice/live/{}",
        encode_path_segment(&started.session_id)
    );
    let ws = transport.connect_websocket(&ws_path).await?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let (tx, mut rx) = mpsc::channel::<LiveOutbound>(OUTBOUND_QUEUE_CAP);
    let muted = Arc::new(AtomicBool::new(false));
    let writer_muted = Arc::clone(&muted);
    let on_event = Arc::new(on_event);
    let on_pcm = Arc::new(on_pcm);

    let handle =
        tokio::runtime::Handle::try_current().unwrap_or_else(|_| car_runtime().handle().clone());
    let writer_handle = handle.spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                LiveOutbound::Pcm(bytes) => {
                    if writer_muted.load(Ordering::Acquire) {
                        continue;
                    }
                    if ws_tx.send(Message::Binary(bytes.into())).await.is_err() {
                        break;
                    }
                }
                LiveOutbound::JsonText(text) => {
                    if ws_tx.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                LiveOutbound::Stop => {
                    let stop_json = r#"{"type":"stop","reason":"client_stop"}"#.to_owned();
                    let _ = ws_tx.send(Message::Text(stop_json.into())).await;
                    let _ = ws_tx.send(Message::Close(None)).await;
                    let _ = ws_tx.close().await;
                    break;
                }
            }
        }
    });

    let session_id_for_reader = started.session_id.clone();
    let reader_handle = handle.spawn(async move {
        let mut saw_closed_event = false;
        while let Some(frame) = ws_rx.next().await {
            match frame {
                Ok(Message::Binary(bytes)) => {
                    if !bytes.is_empty() {
                        on_pcm(bytes.as_ref());
                    }
                }
                Ok(Message::Text(text)) => {
                    let s = text.as_str();
                    if s.contains("\"type\":\"closed\"") || s.contains("\"type\": \"closed\"") {
                        saw_closed_event = true;
                    }
                    on_event(s);
                }
                Ok(Message::Close(_)) => break,
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                Err(_) => break,
            }
        }
        if !saw_closed_event {
            on_event(r#"{"type":"closed","reason":"disconnected"}"#);
        }
        if let Some(removed) = sessions()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&session_id_for_reader)
        {
            removed.writer_handle.abort();
        }
    });

    let previous = sessions()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            started.session_id.clone(),
            ActiveLiveSession {
                tx,
                muted,
                reader_handle,
                writer_handle,
            },
        );
    if let Some(prev) = previous {
        let _ = prev.tx.try_send(LiveOutbound::Stop);
        prev.reader_handle.abort();
    }

    Ok(started)
}

/// Queues one 16 kHz mono PCM16 chunk for transmission on an active Live Voice session.
///
/// Non-blocking (`try_send`) so real-time audio capture threads never stall.
pub fn push_pcm(session_id: &str, pcm_bytes: &[u8]) -> Result<(), CarError> {
    if session_id.trim().is_empty() {
        return Err(CarError::invalid_request("sessionId is required"));
    }
    if pcm_bytes.is_empty() {
        return Ok(());
    }
    if pcm_bytes.len() > MAX_PCM_FRAME_BYTES {
        return Err(CarError::invalid_request(
            "PCM frame exceeds LIVE_VOICE_MAX_PCM_FRAME_BYTES",
        ));
    }

    let (tx, muted) = {
        let map = sessions().lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = map.get(session_id) else {
            return Err(CarError::new(
                CarErrorCode::SessionNotFound,
                "Live Voice session not found.",
            ));
        };
        (entry.tx.clone(), Arc::clone(&entry.muted))
    };

    if muted.load(Ordering::Acquire) {
        return Ok(());
    }

    match tx.try_send(LiveOutbound::Pcm(pcm_bytes.to_vec())) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(CarError::new(
            CarErrorCode::SessionNotFound,
            "Live Voice session is closed.",
        )),
    }
}

/// Sends `{"type":"barge_in"}` to interrupt the assistant immediately.
pub fn barge_in(session_id: &str) -> Result<(), CarError> {
    send_client_json(session_id, r#"{"type":"barge_in"}"#.to_owned())
}

/// Sends a typed text message inside an active Live Voice session.
#[allow(dead_code)]
pub fn send_typed_text(session_id: &str, text: &str) -> Result<(), CarError> {
    let payload = serde_json::json!({
        "type": "typed_text",
        "text": text,
    })
    .to_string();
    send_client_json(session_id, payload)
}

fn send_client_json(session_id: &str, json: String) -> Result<(), CarError> {
    let tx = {
        let map = sessions().lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = map.get(session_id) else {
            return Err(CarError::new(
                CarErrorCode::SessionNotFound,
                "Live Voice session not found.",
            ));
        };
        entry.tx.clone()
    };
    match tx.try_send(LiveOutbound::JsonText(json)) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => Err(CarError::new(
            CarErrorCode::Unreachable,
            "Live Voice outbound queue is full.",
        )),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(CarError::new(
            CarErrorCode::SessionNotFound,
            "Live Voice session is closed.",
        )),
    }
}

/// Mutes or unmutes outbound microphone PCM forwarding on an active Live Voice session.
pub fn set_muted(session_id: &str, muted: bool) -> Result<(), CarError> {
    let map = sessions().lock().unwrap_or_else(PoisonError::into_inner);
    let Some(entry) = map.get(session_id) else {
        return Err(CarError::new(
            CarErrorCode::SessionNotFound,
            "Live Voice session not found.",
        ));
    };
    entry.muted.store(muted, Ordering::Release);
    Ok(())
}

/// Stops an active Live Voice session and tears down its WebSocket pumps.
pub fn stop_live(session_id: &str) -> Result<(), CarError> {
    let removed = sessions()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(session_id);
    let Some(entry) = removed else {
        return Err(CarError::new(
            CarErrorCode::SessionNotFound,
            "Live Voice session not found.",
        ));
    };
    let _ = entry.tx.try_send(LiveOutbound::Stop);
    entry.reader_handle.abort();
    // Allow writer a brief window to flush the Stop + Close frames, then abort if stuck.
    let handle =
        tokio::runtime::Handle::try_current().unwrap_or_else(|_| car_runtime().handle().clone());
    handle.spawn(async move {
        let mut writer = entry.writer_handle;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(250), &mut writer).await;
        writer.abort();
    });
    Ok(())
}

#[cfg(test)]
pub(crate) fn is_session_active(session_id: &str) -> bool {
    sessions()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(session_id)
}
