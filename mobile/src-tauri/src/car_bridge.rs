//! Commands over [`ferryx_mobile_ffi::car_bridge`]: car credentials and Live Voice V2.

use std::sync::Arc;

use ferryx_mobile_ffi::car_bridge::{
    self as core, CarCredentials, CarError, CarLiveStartRequest, CarLiveStartResponse, CarStore,
    LiveVoiceEvents,
};
use tauri::Emitter;

/// Tauri window event emitted for every Live Voice V2 JSON frame from the host.
const LIVE_VOICE_EVENT: &str = "ferryx:live-voice-event";

struct PageEvents(tauri::AppHandle);

impl LiveVoiceEvents for PageEvents {
    fn on_event(&self, event_json: String) {
        if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&event_json) {
            let _ = self.0.emit(LIVE_VOICE_EVENT, payload);
        }
    }
}

/// Resolves the platform [`CarStore`] for a Tauri command invocation.
fn store(app: &tauri::AppHandle) -> Result<CarStore, CarError> {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        let _ = app;
        CarStore::phone()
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
    core::sync_credentials(store(&app)?, credentials).await
}

/// Clears all stored car credentials and cached device tokens.
#[tauri::command]
pub async fn clear_car_credentials(app: tauri::AppHandle) -> Result<(), CarError> {
    core::clear_credentials(store(&app)?).await
}

/// Starts a native Live Voice V2 session and forwards host events as `ferryx:live-voice-event`.
#[tauri::command]
pub async fn native_live_audio_start(
    app: tauri::AppHandle,
    request: Option<CarLiveStartRequest>,
) -> Result<CarLiveStartResponse, CarError> {
    let store = store(&app)?;
    core::start_live_voice(
        store,
        request.unwrap_or_default(),
        Arc::new(PageEvents(app)),
    )
    .await
}

/// Interrupts assistant playback / generation on an active Live Voice V2 session.
#[tauri::command]
pub async fn native_live_audio_barge_in(session_id: String) -> Result<(), CarError> {
    core::barge_in_live_voice(&session_id)
}

/// Mutes or unmutes microphone PCM forwarding on an active Live Voice V2 session.
#[tauri::command]
pub async fn native_live_audio_set_muted(session_id: String, muted: bool) -> Result<(), CarError> {
    core::mute_live_voice(&session_id, muted)
}

/// Stops an active Live Voice V2 session and releases native audio resources.
#[tauri::command]
pub async fn native_live_audio_stop(session_id: String) -> Result<(), CarError> {
    core::stop_live_voice(&session_id)
}
