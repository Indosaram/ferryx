//! Thin Tauri command wrappers over [`ferryx_hub_runtime::voice_call`].

use super::error::IpcError;
pub use ferryx_hub_runtime::voice_call::{SpeechKeyState, SpokenAudio, VoiceCallStatus};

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
pub async fn cmd_voice_call_transcribe(wav_base64: String) -> Result<serde_json::Value, IpcError> {
    ferryx_hub_runtime::voice_call::voice_call_transcribe(wav_base64).await
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub async fn cmd_voice_call_speak(text: String) -> Result<SpokenAudio, IpcError> {
    ferryx_hub_runtime::voice_call::voice_call_speak(text).await
}
