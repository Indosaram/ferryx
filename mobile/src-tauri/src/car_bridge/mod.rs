//! Common Rust E2EE Car Bridge for iOS CarPlay, Android Auto, and Live Voice V2.
//!
//! Provides a single cross-platform implementation for:
//! - Encrypted/platform-backed credential and cached device-token storage (`credentials`)
//! - Direct HTTPS/WSS and Account Noise IK E2EE HTTP/1.1 + WebSocket transport (`transport`)
//! - Supervisor chat, pending decision triage, utterance resolution, and status (`client`)
//! - Full-duplex PCM16 + JSON Live Voice V2 session management (`live_session`)
//! - iOS C ABI exports (`ffi_ios`), Android JNI exports (`jni_android`), and Tauri commands.

pub mod client;
pub mod credentials;
#[cfg(target_os = "ios")]
pub mod ffi_ios;
#[cfg(target_os = "android")]
pub mod jni_android;
pub mod live_session;
pub mod transport;

#[cfg(test)]
mod tests;

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

#[allow(unused_imports)]
pub use client::{
    cap_spoken_reply, resolve_utterance_option, CarBridgeStatus, CarClient, CarDecision,
    CarRecentMessage, CarResolvedDecision, CarTurnRequest, CarTurnResponse,
};
#[allow(unused_imports)]
pub use credentials::{
    CachedDeviceToken, CarAccountMachine, CarCredentials, CarStore, DeviceTokenCache,
};
#[allow(unused_imports)]
pub use live_session::{CarLiveStartRequest, CarLiveStartResponse};

/// Tauri window event emitted for every Live Voice V2 JSON frame from the host.
pub const LIVE_VOICE_EVENT: &str = "ferryx:live-voice-event";

static LIVE_EVENT_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Retains the Tauri `AppHandle` so Android's `LiveVoiceForegroundService` -> JNI callback can
/// forward host `LiveVoiceServerEvent` JSON payloads to the webview when active.
pub(crate) fn remember_live_app(app: tauri::AppHandle) {
    let _ = LIVE_EVENT_APP.set(app);
}

/// Emits a host `LiveVoiceServerEvent` JSON string onto `LIVE_VOICE_EVENT` if Tauri is live.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn emit_live_event_to_app(event_json: &str) {
    use tauri::Emitter;
    let Some(app) = LIVE_EVENT_APP.get() else {
        return;
    };
    if let Ok(payload) = serde_json::from_str::<serde_json::Value>(event_json) {
        let _ = app.emit(LIVE_VOICE_EVENT, payload);
    }
}

/// Structured refusal code shared across Rust, Swift FFI, Kotlin JNI, and Tauri IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CarErrorCode {
    NotSignedIn,
    NotPermitted,
    MachineKeyChanged,
    MachineOffline,
    HandshakeFailed,
    Unreachable,
    Timeout,
    Stale,
    Standby,
    InvalidRequest,
    StoreFailed,
    LiveUnavailable,
    SessionNotFound,
    BadReply,
}

impl CarErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotSignedIn => "NOT_SIGNED_IN",
            Self::NotPermitted => "NOT_PERMITTED",
            Self::MachineKeyChanged => "MACHINE_KEY_CHANGED",
            Self::MachineOffline => "MACHINE_OFFLINE",
            Self::HandshakeFailed => "HANDSHAKE_FAILED",
            Self::Unreachable => "UNREACHABLE",
            Self::Timeout => "TIMEOUT",
            Self::Stale => "STALE",
            Self::Standby => "STANDBY",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::StoreFailed => "STORE_FAILED",
            Self::LiveUnavailable => "LIVE_UNAVAILABLE",
            Self::SessionNotFound => "SESSION_NOT_FOUND",
            Self::BadReply => "BAD_REPLY",
        }
    }
}

/// Structured error returned by all Car Bridge operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CarError {
    pub code: CarErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl CarError {
    pub fn new(code: CarErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            holder_machine_id: None,
            holder_label: None,
            status: None,
        }
    }

    pub fn store_failed(message: impl Into<String>) -> Self {
        Self::new(CarErrorCode::StoreFailed, message)
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(CarErrorCode::InvalidRequest, message)
    }

    pub fn not_signed_in() -> Self {
        Self::new(
            CarErrorCode::NotSignedIn,
            "Sign in to Ferryx on your phone to use this screen.",
        )
    }

    pub fn not_permitted(message: impl Into<String>) -> Self {
        Self::new(CarErrorCode::NotPermitted, message)
    }

    pub fn bad_reply(status: u16, message: impl Into<String>) -> Self {
        Self {
            code: CarErrorCode::BadReply,
            message: message.into(),
            holder_machine_id: None,
            holder_label: None,
            status: Some(status),
        }
    }

    pub fn standby(holder_machine_id: Option<String>, holder_label: Option<String>) -> Self {
        let label = holder_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("another computer");
        Self {
            code: CarErrorCode::Standby,
            message: format!(
                "Your supervisor runs on {label}, which the car cannot reach. Open Ferryx on your phone."
            ),
            holder_machine_id,
            holder_label,
            status: Some(409),
        }
    }

    pub fn from_bridge(error: crate::attach_bridge::BridgeError) -> Self {
        use crate::attach_bridge::BridgeError;
        match error {
            BridgeError::MachineKeyChanged => Self::new(
                CarErrorCode::MachineKeyChanged,
                "The computer no longer proves the key this phone pinned.",
            ),
            BridgeError::HandshakeFailed => Self::new(
                CarErrorCode::HandshakeFailed,
                "The encrypted handshake did not complete.",
            ),
            BridgeError::Unauthenticated => Self::new(
                CarErrorCode::NotPermitted,
                "The computer does not recognise this phone.",
            ),
            BridgeError::Unreachable => Self::new(
                CarErrorCode::Unreachable,
                "The computer could not be reached.",
            ),
            BridgeError::Timeout => Self::new(
                CarErrorCode::Timeout,
                "The computer did not answer in time.",
            ),
            BridgeError::InvalidRequest => Self::new(
                CarErrorCode::InvalidRequest,
                "The attach tunnel request was not valid.",
            ),
            BridgeError::StoreFailed => Self::new(
                CarErrorCode::StoreFailed,
                "The phone could not read or save its attach keys.",
            ),
        }
    }
}

impl std::fmt::Display for CarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for CarError {}

/// Flat cross-platform error JSON compatible with both iOS Swift (`CarPlayRustBridge.swift`)
/// and Android Kotlin (`CarBridgeJson`).
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn wire_error_json(err: &CarError) -> serde_json::Value {
    let nested_code = match err.code {
        CarErrorCode::Standby => "SUPERVISOR_STANDBY",
        other => other.as_str(),
    };
    let mut details = serde_json::Map::new();
    if let Some(ref id) = err.holder_machine_id {
        details.insert("holderMachineId".into(), serde_json::json!(id));
    }
    if let Some(ref label) = err.holder_label {
        details.insert("holderLabel".into(), serde_json::json!(label));
    }

    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), serde_json::json!(false));
    obj.insert(
        "status".into(),
        serde_json::json!(if err.code == CarErrorCode::Standby {
            "standby"
        } else {
            "error"
        }),
    );
    obj.insert("errorCode".into(), serde_json::json!(err.code.as_str()));
    obj.insert("errorMessage".into(), serde_json::json!(err.message));
    if let Some(ref id) = err.holder_machine_id {
        obj.insert("holderMachineId".into(), serde_json::json!(id));
    }
    if let Some(ref label) = err.holder_label {
        obj.insert("holderLabel".into(), serde_json::json!(label));
    }
    obj.insert(
        "error".into(),
        serde_json::json!({
            "code": nested_code,
            "message": err.message,
            "details": details,
        }),
    );
    serde_json::Value::Object(obj)
}

/// Encodes `CarBridgeStatus` with both frozen fields (`liveAvailable`, `liveProvider`,
/// `errorCode`, `errorMessage`) and Android Kotlin aliases (`liveVoiceAvailable`,
/// `liveVoiceProvider`, `error`) when needed.
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn wire_status_json(status: &CarBridgeStatus, include_android_aliases: bool) -> String {
    let mut value = serde_json::to_value(status).unwrap_or_else(|_| {
        serde_json::json!({
            "signedIn": false,
            "liveAvailable": false,
            "pendingDecisionCount": 0
        })
    });
    if include_android_aliases {
        if let Some(map) = value.as_object_mut() {
            map.insert(
                "liveVoiceAvailable".into(),
                serde_json::json!(status.live_available),
            );
            if let Some(ref provider) = status.live_provider {
                map.insert("liveVoiceProvider".into(), serde_json::json!(provider));
            }
            if let Some(ref msg) = status.error_message {
                map.insert("error".into(), serde_json::json!(msg));
            } else if let Some(code) = status.error_code {
                map.insert("error".into(), serde_json::json!(code.as_str()));
            }
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| {
        r#"{"signedIn":false,"liveAvailable":false,"pendingDecisionCount":0}"#.to_owned()
    })
}

/// Flat JSON response for `send_turn` matching both Swift and Kotlin decoders.
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn wire_turn_json(result: Result<CarTurnResponse, CarError>) -> String {
    let val = match result {
        Ok(resp) => {
            let mut value = serde_json::to_value(&resp).unwrap_or_default();
            if let Some(map) = value.as_object_mut() {
                map.insert("ok".into(), serde_json::json!(true));
                map.insert("replyText".into(), serde_json::json!(resp.reply));
            }
            value
        }
        Err(err) => wire_error_json(&err),
    };
    serde_json::to_string(&val)
        .unwrap_or_else(|_| r#"{"ok":false,"errorCode":"BAD_REPLY"}"#.to_owned())
}

/// Flat JSON response for `list_decisions` (`{ "ok": true, "decisions": [...] }`).
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn wire_decisions_json(result: Result<Vec<CarDecision>, CarError>) -> String {
    let val = match result {
        Ok(decisions) => serde_json::json!({
            "ok": true,
            "decisions": decisions,
        }),
        Err(err) => wire_error_json(&err),
    };
    serde_json::to_string(&val)
        .unwrap_or_else(|_| r#"{"ok":false,"errorCode":"BAD_REPLY"}"#.to_owned())
}

/// Flat JSON response for `list_recent_messages` (`{ "ok": true, "messages": [...] }`).
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub(crate) fn wire_recent_messages_json(result: Result<Vec<CarRecentMessage>, CarError>) -> String {
    let val = match result {
        Ok(messages) => serde_json::json!({
            "ok": true,
            "messages": messages,
        }),
        Err(err) => wire_error_json(&err),
    };
    serde_json::to_string(&val)
        .unwrap_or_else(|_| r#"{"ok":false,"errorCode":"BAD_REPLY"}"#.to_owned())
}

/// Flat JSON response for `answer_decision` (`{ "ok": true, "status": "answered", "answered": true }`).
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn wire_answer_decision_json(result: Result<(), CarError>) -> String {
    let val = match result {
        Ok(()) => serde_json::json!({
            "ok": true,
            "status": "answered",
            "answered": true,
        }),
        Err(err) => wire_error_json(&err),
    };
    serde_json::to_string(&val)
        .unwrap_or_else(|_| r#"{"ok":false,"errorCode":"BAD_REPLY"}"#.to_owned())
}

/// Flat JSON response for `live_start` matching both Swift and Kotlin decoders.
#[cfg_attr(
    not(any(target_os = "ios", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn wire_live_start_json(result: Result<CarLiveStartResponse, CarError>) -> String {
    let val = match result {
        Ok(resp) => {
            let mut value = serde_json::to_value(&resp).unwrap_or_default();
            if let Some(map) = value.as_object_mut() {
                map.insert("ok".into(), serde_json::json!(true));
            }
            value
        }
        Err(err) => wire_error_json(&err),
    };
    serde_json::to_string(&val)
        .unwrap_or_else(|_| r#"{"ok":false,"errorCode":"BAD_REPLY"}"#.to_owned())
}

/// Resolves the platform [`CarStore`] for a Tauri command invocation.
fn tauri_store(app: &tauri::AppHandle) -> Result<CarStore, CarError> {
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        Ok(CarStore::ios())
    }
    #[cfg(target_os = "android")]
    {
        let _ = app;
        CarStore::android_from_ndk_context()
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        use tauri::Manager;
        let dir = app
            .path()
            .app_data_dir()
            .map(|dir| dir.join("car-bridge"))
            .map_err(|e| CarError::store_failed(format!("app data dir unavailable: {e}")))?;
        Ok(CarStore::dir(dir))
    }
}

/// Persists Direct or Account credentials for CarPlay / Android Auto / Live Voice V2.
#[tauri::command]
pub async fn sync_car_credentials(
    app: tauri::AppHandle,
    credentials: CarCredentials,
) -> Result<(), CarError> {
    let store = tauri_store(&app)?;
    tauri::async_runtime::spawn_blocking(move || store.save_credentials(&credentials))
        .await
        .map_err(|e| CarError::store_failed(format!("car credentials worker failed: {e}")))?
}

/// Clears all stored car credentials and cached device tokens.
#[tauri::command]
pub async fn clear_car_credentials(app: tauri::AppHandle) -> Result<(), CarError> {
    let store = tauri_store(&app)?;
    tauri::async_runtime::spawn_blocking(move || store.clear_all())
        .await
        .map_err(|e| CarError::store_failed(format!("car credentials worker failed: {e}")))?
}

/// Starts a native Live Voice V2 session and forwards host events as `ferryx:live-voice-event`.
///
/// - On Android, delegates audio capture, Bluetooth SCO/HFP routing, and playback to
///   `com.ferryx.mobile.auto.LiveVoiceForegroundService` via JNI; its `nativeLiveStart` call
///   resolves this command and forwards every `LiveVoiceServerEvent` to the webview.
/// - On iOS and host targets, opens the session directly over `CarTransport` and emits every
///   host `LiveVoiceServerEvent` onto `ferryx:live-voice-event`.
#[tauri::command]
pub async fn native_live_audio_start(
    app: tauri::AppHandle,
    request: Option<CarLiveStartRequest>,
) -> Result<CarLiveStartResponse, CarError> {
    remember_live_app(app.clone());
    let req = request.unwrap_or_default();

    #[cfg(target_os = "android")]
    {
        jni_android::start_via_foreground_service(req).await
    }

    #[cfg(not(target_os = "android"))]
    {
        use tauri::Emitter;

        let store = tauri_store(&app)?;
        let emit_app = app.clone();
        let on_event = move |event_json: &str| {
            if let Ok(payload) = serde_json::from_str::<serde_json::Value>(event_json) {
                let _ = emit_app.emit(LIVE_VOICE_EVENT, payload);
            }
        };
        let on_pcm = move |_pcm_bytes: &[u8]| {};
        live_session::start_live(store, req, on_event, on_pcm).await
    }
}

/// Interrupts assistant playback / generation on an active Live Voice V2 session.
#[tauri::command]
pub async fn native_live_audio_barge_in(session_id: String) -> Result<(), CarError> {
    #[cfg(target_os = "android")]
    {
        if jni_android::foreground_service_barge_in() {
            return Ok(());
        }
    }
    live_session::barge_in(&session_id)
}

/// Mutes or unmutes microphone PCM forwarding on an active Live Voice V2 session.
#[tauri::command]
pub async fn native_live_audio_set_muted(session_id: String, muted: bool) -> Result<(), CarError> {
    #[cfg(target_os = "android")]
    {
        let _ = jni_android::foreground_service_set_muted(muted);
    }
    live_session::set_muted(&session_id, muted)
}

/// Stops an active Live Voice V2 session and releases native audio resources.
#[tauri::command]
pub async fn native_live_audio_stop(session_id: String) -> Result<(), CarError> {
    #[cfg(target_os = "android")]
    {
        let stopped_svc = jni_android::foreground_service_stop();
        let local_res = live_session::stop_live(&session_id);
        return if stopped_svc { Ok(()) } else { local_res };
    }
    #[cfg(not(target_os = "android"))]
    {
        live_session::stop_live(&session_id)
    }
}
