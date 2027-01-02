//! Thin Tauri command wrappers over [`ferryx_hub_runtime::voice_call`].

use super::error::IpcError;
pub use ferryx_hub_runtime::voice_call::{
    LiveVoiceDesktopStartResponse, LiveVoiceKeyStates, SpeechKeyState, SpokenAudio, VoiceCallStatus,
};

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn cmd_voice_call_status() -> VoiceCallStatus {
    ferryx_hub_runtime::voice_call::voice_call_status()
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_call_key_state() -> Result<SpeechKeyState, IpcError> {
    ferryx_hub_runtime::voice_call::voice_call_key_state().await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_call_set_key(api_key: String) -> Result<SpeechKeyState, IpcError> {
    ferryx_hub_runtime::voice_call::voice_call_set_key(api_key).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_call_transcribe(
    wav_base64: String,
    vocabulary: Option<Vec<String>>,
    locale: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::voice_call::voice_call_transcribe_with_options(
        wav_base64,
        vocabulary.unwrap_or_default(),
        locale,
    )
    .await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn cmd_voice_stt_local_status() -> ferryx_hub::local_stt::LocalSttStatus {
    ferryx_hub_runtime::voice_call::voice_stt_local_status()
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_stt_set_settings(
    engine: String,
    locale: Option<String>,
    whisper_cli_path: Option<String>,
    whisper_model: Option<String>,
    custom_stt_base_url: Option<String>,
) -> Result<ferryx_hub::local_stt::LocalSttStatus, IpcError> {
    ferryx_hub_runtime::voice_call::voice_stt_set_settings(
        engine,
        locale,
        whisper_cli_path,
        whisper_model,
        custom_stt_base_url,
    )
    .await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_stt_request_apple_permission(
) -> Result<ferryx_hub::local_stt::LocalSttStatus, IpcError> {
    ferryx_hub_runtime::voice_call::voice_stt_request_apple_permission().await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_stt_download_whisper_model(
    model_id: String,
) -> Result<ferryx_hub::local_stt::LocalWhisperModelInfo, IpcError> {
    ferryx_hub_runtime::voice_call::voice_stt_download_whisper_model(model_id).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_stt_remove_whisper_model(
    model_id: String,
) -> Result<ferryx_hub::local_stt::LocalSttStatus, IpcError> {
    ferryx_hub_runtime::voice_call::voice_stt_remove_whisper_model(model_id).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_call_speak(text: String) -> Result<SpokenAudio, IpcError> {
    ferryx_hub_runtime::voice_call::voice_call_speak(text).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn cmd_voice_live_capabilities() -> ferryx_hub::live_voice::LiveVoiceCapabilities {
    ferryx_hub_runtime::voice_call::voice_live_capabilities()
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_live_key_states() -> Result<LiveVoiceKeyStates, IpcError> {
    ferryx_hub_runtime::voice_call::voice_live_key_states().await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_live_set_provider_key(
    provider: String,
    api_key: String,
) -> Result<LiveVoiceKeyStates, IpcError> {
    ferryx_hub_runtime::voice_call::voice_live_set_provider_key(provider, api_key).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_live_set_settings(
    provider: String,
    voice: Option<String>,
    model: Option<String>,
) -> Result<ferryx_hub::live_voice::LiveVoiceSettingsSnapshot, IpcError> {
    ferryx_hub_runtime::voice_call::voice_live_set_settings(provider, voice, model).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_voice_live_start(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    request: ferryx_hub::live_voice::LiveVoiceSessionStartRequest,
) -> Result<LiveVoiceDesktopStartResponse, IpcError> {
    ferryx_hub_runtime::voice_call::start_desktop_live_voice_session(
        Some(std::sync::Arc::clone(&daemon_client)),
        request,
    )
    .await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_live_stop(session_id: String) -> Result<bool, IpcError> {
    ferryx_hub_runtime::voice_call::voice_live_stop(session_id).await
}
