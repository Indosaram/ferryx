//! Speech in and out for the Supervisor voice call: the microphone recording becomes text, and
//! the supervisor's own receipt becomes audio. Spoken replies always go through the OpenAI
//! Realtime voice on the machine's Codex sign-in (`ferryx_hub::realtime_speech`); no speech key
//! is used for them.
//!
//! Nothing here touches the daemon or Tauri. A transcript goes back to the UI, which sends it
//! through `cmd_supervisor_request` exactly like a typed message, and the spoken reply is the
//! receipt of that request. The surface never invents an answer the hub did not give.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::Serialize;

/// A recording larger than this is refused before it is decoded.
const MAX_WAV_BYTES: usize = 8 * 1024 * 1024;

/// Spoken replies are clipped well below the provider limit: a receipt is a sentence or two, and
/// a four-minute answer would cross the IPC boundary as a multi-megabyte WAV.
const SPEECH_LIMIT: usize = 600;

const UNAVAILABLE: &str = "VOICE_UNAVAILABLE";
const INPUT_INVALID: &str = "VOICE_INPUT_INVALID";
const PROVIDER_FAILED: &str = "VOICE_PROVIDER_FAILED";

fn refusal(code: &str, message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Custom(code.to_owned()), message)
}

/// Why the call cannot start, in this surface's words. `None` only when speech works.
///
/// Kept as a pure function of the settings' flags so the three reasons are testable without a
/// provider, and so the Discord wording in `VoiceSettings::unavailable_reason` is never shown here.
fn unavailability(
    built: bool,
    enabled: bool,
    has_stt: bool,
    has_codex: bool,
) -> Option<&'static str> {
    if !built {
        return Some("This build has no speech support. Type the request instead.");
    }
    if !enabled {
        return Some("Voice is switched off. Set OMON_VOICE_ENABLED=1 to talk to the supervisor.");
    }
    if !has_stt && !has_codex {
        return Some(
            "Voice needs a speech key or a Codex sign-in. Set OPENAI_API_KEY, or run `codex login` to dictate free.",
        );
    }
    None
}

/// Spoken replies run only on the Realtime voice, which the Codex sign-in pays for.
fn speak_unavailability(built: bool, enabled: bool, has_codex: bool) -> Option<&'static str> {
    if !built {
        return Some("This build has no speech support.");
    }
    if !enabled {
        return Some("Voice is switched off. Set OMON_VOICE_ENABLED=1 to talk to the supervisor.");
    }
    if !has_codex {
        return Some(
            "Spoken replies use the realtime voice on your Codex sign-in. Run `codex login`.",
        );
    }
    None
}

/// Clips spoken text to `limit` characters at a sentence end, else a word end, so a receipt is
/// never cut mid-word.
fn clip_for_speech(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let head: String = text.chars().take(limit).collect();
    let sentence = head
        .char_indices()
        .rev()
        .find(|(_, ch)| matches!(ch, '.' | '!' | '?'))
        .map(|(index, ch)| index + ch.len_utf8());
    if let Some(end) = sentence {
        return head[..end].trim_end().to_owned();
    }
    match head.rfind(char::is_whitespace) {
        Some(end) if end > 0 => head[..end].trim_end().to_owned(),
        _ => head,
    }
}

/// The recording as bytes, refused unless it is a RIFF/WAVE file of sane size.
fn decode_wav(wav_base64: &str) -> Result<Vec<u8>, IpcError> {
    // Base64 is 4 bytes of text per 3 bytes of data; refuse before allocating for a huge upload.
    if wav_base64.len() > MAX_WAV_BYTES / 3 * 4 + 4 {
        return Err(refusal(
            INPUT_INVALID,
            format!(
                "The recording is larger than {} MiB.",
                MAX_WAV_BYTES / (1024 * 1024)
            ),
        ));
    }
    let bytes = STANDARD
        .decode(wav_base64.as_bytes())
        .map_err(|_| refusal(INPUT_INVALID, "The recording was not valid base64."))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(refusal(INPUT_INVALID, "The recording was not a WAV file."));
    }
    Ok(bytes)
}

/// The call's capability as the surface needs it before it asks for the microphone.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceCallStatus {
    pub available: bool,
    pub reason: Option<&'static str>,
    /// Which credential pays for dictation, so the surface can say "free" without guessing.
    pub stt_source: Option<&'static str>,
    /// Spoken replies need the Codex sign-in for the realtime voice.
    pub speak_available: bool,
    pub speak_reason: Option<&'static str>,
    pub stt_model: Option<String>,
    /// The realtime model that speaks replies.
    pub tts_model: Option<String>,
    pub tts_voice: String,
    /// The rate and channel count the surface records and the provider returns.
    pub sample_rate: u32,
    pub channels: u16,
    pub max_utterance_ms: u64,
    pub min_speech_ms: u64,
    pub silence_ms: u64,
}

/// One spoken reply as a playable WAV, base64 for the IPC boundary.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpokenAudio {
    /// Empty when the text had nothing speakable; the surface then plays nothing.
    pub audio_base64: String,
    pub mime_type: &'static str,
    pub characters: usize,
    pub duration_ms: u64,
}

fn settings() -> ferryx_hub::voice::VoiceSettings {
    // The hub env file is read fresh, not from the daemon's cached copy: a key the owner just
    // saved has to work on the next call without restarting the daemon.
    let file = ferryx_hub::hub_env::read_file_env();
    ferryx_hub::voice::VoiceSettings::from_lookup(&|key| {
        std::env::var(key).ok().or_else(|| file.get(key).cloned())
    })
}

#[cfg(all(test, feature = "hub-voice"))]
mod live {
    use super::*;

    /// The whole call in one hop: the provider speaks a sentence, and the same sentence comes
    /// back as text through the two commands the surface actually invokes. Ignored by default
    /// because it spends provider credit and needs real credentials; run it with
    /// `cargo test --lib voice_call::live -- --ignored`.
    #[tokio::test]
    #[ignore = "live: needs a real Codex sign-in"]
    async fn a_spoken_sentence_transcribes_back_to_itself() {
        let sentence = "The supervisor voice call is working correctly.";
        let spoken = voice_call_speak(sentence.to_owned())
            .await
            .expect("the provider should synthesize the sentence");
        assert!(
            spoken.audio_base64.len() > 1_000,
            "a real clip is expected, got {} base64 bytes",
            spoken.audio_base64.len()
        );
        assert!(
            spoken.duration_ms > 500,
            "clip was {} ms",
            spoken.duration_ms
        );

        let heard = voice_call_transcribe(spoken.audio_base64.clone())
            .await
            .expect("the provider should transcribe the clip it just spoke");
        let text = heard["text"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            text.contains("supervisor") && text.contains("working"),
            "transcript was {text:?}"
        );
    }
}

pub fn voice_call_status() -> VoiceCallStatus {
    let settings = settings();
    let codex = codex_dictation_available();
    let speak_reason =
        speak_unavailability(cfg!(feature = "hub-voice"), voice_enabled(&settings), codex);
    let reason = unavailability(
        cfg!(feature = "hub-voice"),
        voice_enabled(&settings),
        settings.stt().is_some(),
        codex,
    );
    VoiceCallStatus {
        available: reason.is_none(),
        reason,
        stt_source: if settings.stt().is_some() {
            Some("key")
        } else if codex {
            Some("codex")
        } else {
            None
        },
        speak_available: speak_reason.is_none(),
        speak_reason,
        stt_model: settings.stt().map(|endpoint| endpoint.model.clone()),
        tts_model: Some(realtime_model()),
        tts_voice: settings.tts_voice().to_owned(),
        sample_rate: ferryx_hub::voice::OPENAI_PCM_RATE,
        channels: ferryx_hub::voice::OPENAI_PCM_CHANNELS,
        max_utterance_ms: settings.max_speech().as_millis() as u64,
        min_speech_ms: settings.min_speech().as_millis() as u64,
        silence_ms: settings.silence().as_millis() as u64,
    }
}

/// The realtime model for spoken replies: `OMON_REALTIME_MODEL`, else the Codex app's own.
fn realtime_model() -> String {
    let file = ferryx_hub::hub_env::read_file_env();
    std::env::var("OMON_REALTIME_MODEL")
        .ok()
        .or_else(|| file.get("OMON_REALTIME_MODEL").cloned())
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| REALTIME_DEFAULT_MODEL.to_owned())
}

#[cfg(feature = "hub-voice")]
const REALTIME_DEFAULT_MODEL: &str = ferryx_hub::realtime_speech::DEFAULT_REALTIME_MODEL;
#[cfg(not(feature = "hub-voice"))]
const REALTIME_DEFAULT_MODEL: &str = "gpt-realtime-1.5";

/// Where the owner's speech key lives: the hub env file, never an IPC response.
const SPEECH_KEY_VAR: &str = "OPENAI_API_KEY";

/// Whether a speech key is saved, without reading or returning it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechKeyState {
    pub saved: bool,
    /// `file` when the owner saved one, `environment` when only the process has one.
    pub source: Option<&'static str>,
}

pub async fn voice_call_key_state() -> Result<SpeechKeyState, IpcError> {
    run_blocking(|| Ok(speech_key_state())).await
}

fn speech_key_state() -> SpeechKeyState {
    let file = ferryx_hub::hub_env::read_file_env();
    if file
        .get(SPEECH_KEY_VAR)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return SpeechKeyState {
            saved: true,
            source: Some("file"),
        };
    }
    if std::env::var(SPEECH_KEY_VAR).is_ok_and(|value| !value.trim().is_empty()) {
        return SpeechKeyState {
            saved: true,
            source: Some("environment"),
        };
    }
    SpeechKeyState {
        saved: false,
        source: None,
    }
}

/// Saves the owner's speech key for the next call. An empty key removes it.
pub async fn voice_call_set_key(api_key: String) -> Result<SpeechKeyState, IpcError> {
    run_blocking(move || {
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(SPEECH_KEY_VAR.to_owned(), api_key.trim().to_owned());
        ferryx_hub::hub_env::set_file_entries(&entries)
            .map_err(|error| IpcError::internal(error.to_string()))?;
        Ok(speech_key_state())
    })
    .await
}

/// One utterance as text. The caller records at `VoiceCallStatus::sample_rate`.
pub async fn voice_call_transcribe(wav_base64: String) -> Result<serde_json::Value, IpcError> {
    let settings = settings();
    if let Some(reason) = unavailability(
        cfg!(feature = "hub-voice"),
        voice_enabled(&settings),
        settings.stt().is_some(),
        codex_dictation_available(),
    ) {
        return Err(refusal(UNAVAILABLE, reason));
    }
    let wav = decode_wav(&wav_base64)?;
    // A saved key wins: the owner paid for it and expects its model. The Codex sign-in is the
    // fallback that makes dictation work on a machine with no key at all.
    let (text, source) = if settings.stt().is_some() {
        (transcribe_wav(&settings, &wav).await?, "key")
    } else {
        (transcribe_with_codex(&wav).await?, "codex")
    };
    Ok(serde_json::json!({ "text": text.trim(), "source": source }))
}

/// Whether this machine's Codex sign-in can dictate, without reading the token out.
#[cfg(feature = "hub-voice")]
fn codex_dictation_available() -> bool {
    ferryx_hub::codex_speech::available()
}

#[cfg(not(feature = "hub-voice"))]
fn codex_dictation_available() -> bool {
    false
}

/// Enabled when a key is configured, or when a Codex sign-in can dictate instead. The hub
/// derives `enabled` from the presence of a key, so a keyless machine with a Codex login would
/// otherwise be told voice is switched off; an explicit `OMON_VOICE_ENABLED=0` still wins.
fn voice_enabled(settings: &ferryx_hub::voice::VoiceSettings) -> bool {
    if settings.enabled() {
        return true;
    }
    if !codex_dictation_available() {
        return false;
    }
    let file = ferryx_hub::hub_env::read_file_env();
    let explicit = std::env::var("OMON_VOICE_ENABLED")
        .ok()
        .or_else(|| file.get("OMON_VOICE_ENABLED").cloned());
    !matches!(
        explicit.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("0") | Some("false") | Some("no") | Some("off")
    )
}

#[cfg(feature = "hub-voice")]
async fn transcribe_with_codex(wav: &[u8]) -> Result<String, IpcError> {
    ferryx_hub::codex_speech::transcribe(wav)
        .await
        .map_err(|error| refusal(PROVIDER_FAILED, format!("Speech to text failed: {error}")))
}

#[cfg(not(feature = "hub-voice"))]
async fn transcribe_with_codex(_wav: &[u8]) -> Result<String, IpcError> {
    Err(refusal(UNAVAILABLE, "This build has no speech support."))
}

#[cfg(feature = "hub-voice")]
async fn transcribe_wav(
    settings: &ferryx_hub::voice::VoiceSettings,
    wav: &[u8],
) -> Result<String, IpcError> {
    let endpoint = settings
        .stt()
        .ok_or_else(|| refusal(UNAVAILABLE, "No speech-to-text endpoint is configured."))?;
    ferryx_hub::voice::transcribe(endpoint, wav)
        .await
        .map_err(|error| refusal(PROVIDER_FAILED, format!("Speech to text failed: {error}")))
}

#[cfg(not(feature = "hub-voice"))]
async fn transcribe_wav(
    _settings: &ferryx_hub::voice::VoiceSettings,
    _wav: &[u8],
) -> Result<String, IpcError> {
    Err(refusal(UNAVAILABLE, "This build has no speech support."))
}

/// The reply to speak, as a WAV the surface plays from a blob URL.
pub async fn voice_call_speak(text: String) -> Result<SpokenAudio, IpcError> {
    let settings = settings();
    if let Some(reason) = speak_unavailability(
        cfg!(feature = "hub-voice"),
        voice_enabled(&settings),
        codex_dictation_available(),
    ) {
        return Err(refusal(UNAVAILABLE, reason));
    }
    let spoken = ferryx_hub::voice::spoken_text(&text);
    if spoken.is_empty() {
        return Ok(SpokenAudio {
            audio_base64: String::new(),
            mime_type: "audio/wav",
            characters: 0,
            duration_ms: 0,
        });
    }
    let clipped = clip_for_speech(&spoken, SPEECH_LIMIT);
    let pcm = speak_pcm(&settings, &clipped).await?;
    let samples = ferryx_hub::voice::pcm_bytes_to_samples(&pcm);
    let rate = ferryx_hub::voice::OPENAI_PCM_RATE;
    let wav = ferryx_hub::voice::pcm_to_wav(rate, ferryx_hub::voice::OPENAI_PCM_CHANNELS, &samples)
        .map_err(|error| refusal(PROVIDER_FAILED, error))?;
    let duration_ms = if rate == 0 {
        0
    } else {
        (samples.len() as u64 * 1_000) / u64::from(rate)
    };
    Ok(SpokenAudio {
        audio_base64: STANDARD.encode(&wav),
        mime_type: "audio/wav",
        characters: clipped.chars().count(),
        duration_ms,
    })
}

#[cfg(feature = "hub-voice")]
async fn speak_pcm(
    settings: &ferryx_hub::voice::VoiceSettings,
    text: &str,
) -> Result<Vec<u8>, IpcError> {
    ferryx_hub::realtime_speech::synthesize_pcm(&realtime_model(), settings.tts_voice(), text)
        .await
        .map_err(|error| refusal(PROVIDER_FAILED, format!("Realtime voice failed: {error}")))
}

#[cfg(not(feature = "hub-voice"))]
async fn speak_pcm(
    _settings: &ferryx_hub::voice::VoiceSettings,
    _text: &str,
) -> Result<Vec<u8>, IpcError> {
    Err(refusal(UNAVAILABLE, "This build has no speech support."))
}

// Compatibility aliases matching the legacy IPC function names for internal callers (`voice_api`).
pub fn cmd_voice_call_status() -> VoiceCallStatus {
    voice_call_status()
}

pub async fn cmd_voice_call_key_state() -> Result<SpeechKeyState, IpcError> {
    voice_call_key_state().await
}

pub async fn cmd_voice_call_set_key(api_key: String) -> Result<SpeechKeyState, IpcError> {
    voice_call_set_key(api_key).await
}

pub async fn cmd_voice_call_transcribe(wav_base64: String) -> Result<serde_json::Value, IpcError> {
    voice_call_transcribe(wav_base64).await
}

pub async fn cmd_voice_call_speak(text: String) -> Result<SpokenAudio, IpcError> {
    voice_call_speak(text).await
}

// ============================================================================
// Live Voice V2 (full-duplex OpenAI Realtime, Gemini Live, Codex Realtime)
// ============================================================================

/// Saved/env key presence for every Live Voice V2 provider, never returning secret values.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceKeyStates {
    pub openai: SpeechKeyState,
    pub gemini: SpeechKeyState,
    pub codex: bool,
}

/// Response returned by desktop `cmd_voice_live_start`: either `sdpAnswer` (OpenAI WebRTC) or a
/// single-use loopback `wsUrl` (`ws://127.0.0.1:<port>/live/<sessionId>?token=...`) for `PcmWs`.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceDesktopStartResponse {
    pub session_id: String,
    pub provider: ferryx_hub::live_voice::LiveVoiceProvider,
    pub transport: ferryx_hub::live_voice::LiveVoiceTransport,
    pub model: String,
    pub voice: String,
    pub sample_rate_in_hz: u32,
    pub sample_rate_out_hz: u32,
    pub thread_id: Option<String>,
    pub pending_decision_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp_answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
}

const MAX_DESKTOP_LIVE_SESSIONS: usize = 4;
const DESKTOP_WS_ACCEPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

struct DesktopLiveSessionRegistry {
    sessions: std::sync::Mutex<std::collections::HashMap<String, tokio::sync::watch::Sender<bool>>>,
}

impl DesktopLiveSessionRegistry {
    fn new() -> Self {
        Self {
            sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn insert(
        &self,
        session_id: String,
        stop_tx: tokio::sync::watch::Sender<bool>,
    ) -> Result<(), IpcError> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        sessions.retain(|_, tx| !*tx.borrow());
        if sessions.len() >= MAX_DESKTOP_LIVE_SESSIONS {
            return Err(refusal(
                INPUT_INVALID,
                "Too many active desktop live voice sessions (maximum 4).",
            ));
        }
        sessions.insert(session_id, stop_tx);
        Ok(())
    }

    fn stop(&self, session_id: &str) -> bool {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(stop_tx) = sessions.remove(session_id) {
            let _ = stop_tx.send(true);
            true
        } else {
            false
        }
    }

    fn remove(&self, session_id: &str) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        sessions.remove(session_id);
    }
}

fn desktop_live_registry() -> &'static DesktopLiveSessionRegistry {
    static REGISTRY: std::sync::OnceLock<DesktopLiveSessionRegistry> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(DesktopLiveSessionRegistry::new)
}

fn key_state_from_source(
    source: Option<ferryx_hub::live_voice::LiveVoiceKeySource>,
) -> SpeechKeyState {
    match source {
        Some(ferryx_hub::live_voice::LiveVoiceKeySource::File) => SpeechKeyState {
            saved: true,
            source: Some("file"),
        },
        Some(ferryx_hub::live_voice::LiveVoiceKeySource::Environment) => SpeechKeyState {
            saved: true,
            source: Some("environment"),
        },
        Some(ferryx_hub::live_voice::LiveVoiceKeySource::Codex) => SpeechKeyState {
            saved: true,
            source: Some("codex"),
        },
        None => SpeechKeyState {
            saved: false,
            source: None,
        },
    }
}

fn live_key_states() -> LiveVoiceKeyStates {
    let file = ferryx_hub::hub_env::read_file_env();
    let proc_env = |key: &str| std::env::var(key).ok();
    LiveVoiceKeyStates {
        openai: key_state_from_source(ferryx_hub::live_voice::openai_key_source_from(
            &file, &proc_env,
        )),
        gemini: key_state_from_source(ferryx_hub::live_voice::gemini_key_source_from(
            &file, &proc_env,
        )),
        codex: codex_dictation_available(),
    }
}

/// Live Voice V2 capability summary across OpenAI, Gemini, and Codex providers.
pub fn voice_live_capabilities() -> ferryx_hub::live_voice::LiveVoiceCapabilities {
    ferryx_hub::live_voice::capabilities()
}

/// Provider key/login presence without exposing secret values.
pub async fn voice_live_key_states() -> Result<LiveVoiceKeyStates, IpcError> {
    run_blocking(|| Ok(live_key_states())).await
}

/// Persists (or clears when empty) an API key for `"openai"` (`OPENAI_API_KEY`) or
/// `"gemini"` (`GEMINI_API_KEY`) in the hub env file.
pub async fn voice_live_set_provider_key(
    provider: String,
    api_key: String,
) -> Result<LiveVoiceKeyStates, IpcError> {
    run_blocking(move || {
        let normalized = provider.trim().to_ascii_lowercase();
        let trimmed_key = api_key.trim().to_owned();
        let mut entries = std::collections::BTreeMap::new();
        match normalized.as_str() {
            "openai" => {
                entries.insert(
                    ferryx_hub::live_voice::ENV_OPENAI_API_KEY.to_owned(),
                    trimmed_key,
                );
            }
            "gemini" | "google" => {
                let clearing = trimmed_key.is_empty();
                entries.insert(
                    ferryx_hub::live_voice::ENV_GEMINI_API_KEY.to_owned(),
                    trimmed_key,
                );
                if clearing {
                    let existing = ferryx_hub::hub_env::read_file_env();
                    if existing.contains_key(ferryx_hub::live_voice::ENV_GOOGLE_API_KEY) {
                        entries.insert(
                            ferryx_hub::live_voice::ENV_GOOGLE_API_KEY.to_owned(),
                            String::new(),
                        );
                    }
                }
            }
            other => {
                return Err(IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    format!("Unsupported live voice key provider `{other}`; expected `openai` or `gemini`."),
                ));
            }
        }
        ferryx_hub::hub_env::set_file_entries(&entries)
            .map_err(|error| IpcError::internal(error.to_string()))?;
        Ok(live_key_states())
    })
    .await
}

/// Persists Live Voice V2 provider/voice/model preferences in `hub_env`.
pub async fn voice_live_set_settings(
    provider: String,
    voice: Option<String>,
    model: Option<String>,
) -> Result<ferryx_hub::live_voice::LiveVoiceSettingsSnapshot, IpcError> {
    run_blocking(move || {
        let parsed_provider =
            ferryx_hub::live_voice::LiveVoiceProviderPreference::parse(&provider).ok_or_else(
                || {
                    IpcError::new(
                        IpcErrorCode::InvalidArgument,
                        format!(
                            "Invalid live voice provider `{provider}`; expected auto, openai, gemini, or codex."
                        ),
                    )
                },
            )?;
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            ferryx_hub::live_voice::ENV_LIVE_VOICE_PROVIDER.to_owned(),
            parsed_provider.as_str().to_owned(),
        );
        entries.insert(
            ferryx_hub::live_voice::ENV_LIVE_VOICE_VOICE.to_owned(),
            voice.unwrap_or_default().trim().to_owned(),
        );
        entries.insert(
            ferryx_hub::live_voice::ENV_LIVE_VOICE_MODEL.to_owned(),
            model.unwrap_or_default().trim().to_owned(),
        );
        ferryx_hub::hub_env::set_file_entries(&entries)
            .map_err(|error| IpcError::internal(error.to_string()))?;
        Ok(ferryx_hub::live_voice::settings_snapshot())
    })
    .await
}

struct DesktopDaemonToolExecutor<L: ferryx_daemon_client::daemon::client::DaemonLifecycle> {
    daemon_client: Option<std::sync::Arc<ferryx_daemon_client::daemon::client::DaemonClient<L>>>,
    thread_id: tokio::sync::Mutex<Option<String>>,
}

async fn daemon_supervisor_chat<L: ferryx_daemon_client::daemon::client::DaemonLifecycle>(
    client: &ferryx_daemon_client::daemon::client::DaemonClient<L>,
    op: ferryx_hub::supervisor_chat::ops::ChatOp,
) -> Result<serde_json::Value, String> {
    let response = client
        .send_request(crate::daemon::protocol::DaemonRequest::SupervisorChatV1 {
            op,
            supervisor_id: None,
        })
        .await
        .map_err(|err| err.message)?;
    match response {
        crate::daemon::protocol::DaemonResponse::SupervisorChatOk { value } => Ok(value),
        crate::daemon::protocol::DaemonResponse::Error { message, .. } => Err(message),
        _ => Err("Unexpected daemon supervisor chat response".to_owned()),
    }
}

async fn daemon_load_pending_decisions<L: ferryx_daemon_client::daemon::client::DaemonLifecycle>(
    client: &ferryx_daemon_client::daemon::client::DaemonClient<L>,
) -> Result<Vec<ferryx_hub::live_voice::LiveVoicePendingDecision>, String> {
    let response = client
        .send_request(crate::daemon::protocol::DaemonRequest::SupervisorReadV1 {
            request: crate::daemon::protocol::SupervisorReadAction::Panel,
            supervisor_id: None,
        })
        .await
        .map_err(|err| err.message)?;
    let value = match response {
        crate::daemon::protocol::DaemonResponse::SupervisorReadV1Ok { value } => value,
        crate::daemon::protocol::DaemonResponse::Error { message, .. } => return Err(message),
        _ => return Err("Unexpected daemon supervisor panel response".to_owned()),
    };
    let panel: ferryx_hub::supervisor::panel_contract::PanelSnapshot =
        serde_json::from_value(value).map_err(|err| err.to_string())?;
    Ok(crate::remote::live_voice_api::extract_pending_decisions(
        &panel,
    ))
}

async fn daemon_resolve_thread_and_history<
    L: ferryx_daemon_client::daemon::client::DaemonLifecycle,
>(
    client: &ferryx_daemon_client::daemon::client::DaemonClient<L>,
    requested_thread_id: Option<&str>,
    requested_title: Option<&str>,
) -> (
    Option<String>,
    Vec<ferryx_hub::live_voice::LiveVoiceHistoryItem>,
) {
    let mut thread_id = requested_thread_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);

    if thread_id.is_none() {
        let list_op = ferryx_hub::supervisor_chat::ops::ChatOp::ListThreads {
            query: ferryx_hub::supervisor_chat::ThreadListQuery {
                top_level_only: true,
                limit: Some(50),
                ..Default::default()
            },
        };
        if let Ok(list_val) = daemon_supervisor_chat(client, list_op).await {
            thread_id = crate::remote::live_voice_api::find_matching_voice_thread_id(
                &list_val,
                requested_title,
            );
        }
        if thread_id.is_none() {
            let desired_title = requested_title
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Live Voice")
                .to_owned();
            let create_op = ferryx_hub::supervisor_chat::ops::ChatOp::CreateThread {
                input: ferryx_hub::supervisor_chat::CreateThreadInput {
                    title: Some(desired_title),
                    ..Default::default()
                },
            };
            if let Ok(created) = daemon_supervisor_chat(client, create_op).await {
                thread_id = created
                    .get("threadId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
            }
        }
    }

    let history = if let Some(tid) = thread_id.as_deref() {
        let detail_op = ferryx_hub::supervisor_chat::ops::ChatOp::ThreadDetail {
            thread_id: tid.to_owned(),
        };
        match daemon_supervisor_chat(client, detail_op).await {
            Ok(detail) => {
                crate::remote::live_voice_api::extract_history_from_thread_detail(&detail)
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    (thread_id, history)
}

#[async_trait::async_trait]
impl<L: ferryx_daemon_client::daemon::client::DaemonLifecycle + 'static>
    ferryx_hub::live_voice::session::LiveVoiceToolExecutor for DesktopDaemonToolExecutor<L>
{
    async fn ask_supervisor(&self, text: String, mentions: Vec<String>) -> Result<String, String> {
        let Some(client) = &self.daemon_client else {
            return Err("Daemon client is unavailable in this process.".to_owned());
        };
        let mut tid_guard = self.thread_id.lock().await;
        if tid_guard.is_none() {
            let (resolved_tid, _) = daemon_resolve_thread_and_history(client, None, None).await;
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

        let op = ferryx_hub::supervisor_chat::ops::ChatOp::SendTurn {
            thread_id,
            input: ferryx_hub::supervisor_chat::SendTurnInput {
                prompt,
                request_id: Some(uuid::Uuid::new_v4().to_string()),
                ..Default::default()
            },
        };
        let value = daemon_supervisor_chat(client, op).await?;
        crate::remote::live_voice_api::extract_supervisor_turn_reply(&value)
    }

    async fn list_pending_decisions(
        &self,
    ) -> Result<Vec<ferryx_hub::live_voice::LiveVoicePendingDecision>, String> {
        let Some(client) = &self.daemon_client else {
            return Ok(Vec::new());
        };
        daemon_load_pending_decisions(client).await
    }

    async fn answer_decision(
        &self,
        session_ref: String,
        prompt_id: String,
        option_index: usize,
    ) -> Result<ferryx_hub::live_voice::session::LiveVoiceDecisionAnswerResult, String> {
        let Some(client) = &self.daemon_client else {
            return Err("Daemon client is unavailable in this process.".to_owned());
        };
        let current = daemon_load_pending_decisions(client).await?;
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
        let is_recovery_card =
            prompt_id.starts_with(ferryx_hub_proto::supervisor::recovery::CARD_PREFIX);
        let (host_id, session_id) = if is_recovery_card {
            (None, session_ref.clone())
        } else {
            crate::remote::server::agent_control_service::agent_target(
                &session_ref,
                &crate::remote::reference_chat::files::reference_host_id(),
            )
            .map_err(|err| err.message)?
        };

        let request = crate::daemon::protocol::DaemonRequest::AgentControl {
            request: crate::agent_control::AgentControlOp::Answer {
                session_id,
                prompt_id: prompt_id.clone(),
                screen_revision,
                answer: crate::remote::reference_chat::types::ReferencePromptAnswer {
                    option_index: Some(option_u32),
                    ..Default::default()
                },
                request_id: Some(uuid::Uuid::new_v4().to_string()),
            },
            host_id,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };

        match client
            .send_request(request)
            .await
            .map_err(|err| err.message)?
        {
            crate::daemon::protocol::DaemonResponse::AgentControlOk { .. }
            | crate::daemon::protocol::DaemonResponse::SupervisorControlOk { .. } => Ok(
                ferryx_hub::live_voice::session::LiveVoiceDecisionAnswerResult {
                    session_ref,
                    prompt_id,
                    option_index,
                    summary: format!("Selected \"{chosen_label}\"."),
                },
            ),
            crate::daemon::protocol::DaemonResponse::Error { message, .. } => Err(message),
            _ => Err("Unexpected daemon agent control response".to_owned()),
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(serde::Deserialize)]
struct LoopbackTokenQuery {
    token: Option<String>,
}

#[cfg(feature = "hub-voice")]
async fn negotiate_desktop_webrtc(
    resolved: &ferryx_hub::live_voice::ResolvedLiveVoiceSession,
    instructions: &str,
    request: &ferryx_hub::live_voice::LiveVoiceSessionStartRequest,
) -> Result<String, IpcError> {
    let ferryx_hub::live_voice::LiveVoiceCredentials::OpenaiApiKey(api_key) = &resolved.credentials
    else {
        return Err(refusal(
            INPUT_INVALID,
            "OpenAI WebRTC transport requires OpenAI API key credentials.",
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
    .map_err(|error| refusal(PROVIDER_FAILED, error))
}

#[cfg(not(feature = "hub-voice"))]
async fn negotiate_desktop_webrtc(
    _resolved: &ferryx_hub::live_voice::ResolvedLiveVoiceSession,
    _instructions: &str,
    _request: &ferryx_hub::live_voice::LiveVoiceSessionStartRequest,
) -> Result<String, IpcError> {
    Err(refusal(
        UNAVAILABLE,
        "This build has no live voice support compiled in (`hub-voice` feature disabled).",
    ))
}

/// Core desktop Live Voice V2 session starter: binds a single-use `127.0.0.1:0` loopback WS
/// bridge (for `PcmWs`) or negotiates OpenAI WebRTC SDP directly (for `OpenaiWebrtc`), working
/// even when the remote gateway is turned off.
pub async fn start_desktop_live_voice_session<
    L: ferryx_daemon_client::daemon::client::DaemonLifecycle + 'static,
>(
    daemon_client: Option<std::sync::Arc<ferryx_daemon_client::daemon::client::DaemonClient<L>>>,
    request: ferryx_hub::live_voice::LiveVoiceSessionStartRequest,
) -> Result<LiveVoiceDesktopStartResponse, IpcError> {
    let resolved = ferryx_hub::live_voice::resolve_session(&request)
        .map_err(|error| refusal(error.code(), error.message()))?;

    let (thread_id, history) = match &daemon_client {
        Some(client) => {
            daemon_resolve_thread_and_history(
                client,
                request.thread_id.as_deref(),
                request.thread_title.as_deref(),
            )
            .await
        }
        None => (request.thread_id.clone(), Vec::new()),
    };

    let pending_decisions = if request.include_pending_decisions {
        match &daemon_client {
            Some(client) => daemon_load_pending_decisions(client)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let pending_decision_count = pending_decisions.len();
    let instructions = ferryx_hub::live_voice::tools::build_system_instructions(
        request.locale.as_deref(),
        &history,
        &pending_decisions,
    );

    let session_id = uuid::Uuid::new_v4().to_string();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    if resolved.transport == ferryx_hub::live_voice::LiveVoiceTransport::OpenaiWebrtc {
        let sdp_answer = negotiate_desktop_webrtc(&resolved, &instructions, &request).await?;
        desktop_live_registry().insert(session_id.clone(), stop_tx)?;
        return Ok(LiveVoiceDesktopStartResponse {
            session_id,
            provider: resolved.provider,
            transport: resolved.transport,
            model: resolved.model,
            voice: resolved.voice,
            sample_rate_in_hz: ferryx_hub::live_voice::LIVE_VOICE_IN_SAMPLE_RATE_HZ,
            sample_rate_out_hz: ferryx_hub::live_voice::LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
            thread_id,
            pending_decision_count,
            sdp_answer: Some(sdp_answer),
            ws_url: None,
        });
    }

    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| {
            IpcError::internal(format!("Failed to bind live voice loopback: {error}"))
        })?;
    let addr = listener
        .local_addr()
        .map_err(|error| IpcError::internal(format!("Failed to read loopback address: {error}")))?;
    let ws_url = format!(
        "ws://127.0.0.1:{}/live/{session_id}?token={token}",
        addr.port()
    );

    desktop_live_registry().insert(session_id.clone(), stop_tx)?;

    let session_config = ferryx_hub::live_voice::session::LiveVoiceSessionConfig {
        session_id: session_id.clone(),
        provider: resolved.provider,
        model: resolved.model.clone(),
        voice: resolved.voice.clone(),
        instructions,
        pending_decision_count,
        credentials: resolved.credentials,
        ws_url_override: None,
    };

    let executor: std::sync::Arc<dyn ferryx_hub::live_voice::session::LiveVoiceToolExecutor> =
        std::sync::Arc::new(DesktopDaemonToolExecutor {
            daemon_client,
            thread_id: tokio::sync::Mutex::new(thread_id.clone()),
        });

    let pending_config = std::sync::Arc::new(std::sync::Mutex::new(Some(session_config)));
    let (accepted_tx, mut accepted_rx) = tokio::sync::watch::channel(false);
    let expected_session_id = session_id.clone();
    let expected_token = token;
    let route_stop_rx = stop_rx.clone();
    let route_session_id = session_id.clone();

    let app = axum::Router::new().route(
        "/live/{sessionId}",
        axum::routing::get(
            move |ws: axum::extract::ws::WebSocketUpgrade,
                  axum::extract::Path(path_session_id): axum::extract::Path<String>,
                  axum::extract::Query(query): axum::extract::Query<LoopbackTokenQuery>| {
                use axum::response::IntoResponse as _;
                let pending_config = std::sync::Arc::clone(&pending_config);
                let executor = std::sync::Arc::clone(&executor);
                let accepted_tx = accepted_tx.clone();
                let expected_session_id = expected_session_id.clone();
                let expected_token = expected_token.clone();
                let route_stop_rx = route_stop_rx.clone();
                let route_session_id = route_session_id.clone();
                async move {
                    if path_session_id != expected_session_id {
                        return axum::http::StatusCode::NOT_FOUND.into_response();
                    }
                    let token_matches = query
                        .token
                        .as_deref()
                        .is_some_and(|provided| {
                            constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
                        });
                    if !token_matches {
                        return axum::http::StatusCode::UNAUTHORIZED.into_response();
                    }
                    let Some(config) = pending_config
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take()
                    else {
                        return axum::http::StatusCode::CONFLICT.into_response();
                    };
                    ws.max_message_size(ferryx_hub::live_voice::LIVE_VOICE_MAX_PCM_FRAME_BYTES)
                        .on_upgrade(move |socket| async move {
                            let _ = accepted_tx.send(true);
                            crate::remote::live_voice_api::serve_session_socket(
                                socket,
                                config,
                                executor,
                                route_stop_rx,
                                None,
                            )
                            .await;
                            desktop_live_registry().remove(&route_session_id);
                        })
                }
            },
        ),
    );

    let cleanup_session_id = session_id.clone();
    let mut shutdown_stop_rx = stop_rx;
    let accepted_check = accepted_rx.clone();
    tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            tokio::select! {
                _ = accepted_rx.wait_for(|accepted| *accepted) => {}
                _ = shutdown_stop_rx.wait_for(|stopped| *stopped) => {}
                _ = tokio::time::sleep(DESKTOP_WS_ACCEPT_TIMEOUT) => {}
            }
        });
        let _ = server.await;
        if !*accepted_check.borrow() {
            desktop_live_registry().remove(&cleanup_session_id);
        }
    });

    Ok(LiveVoiceDesktopStartResponse {
        session_id,
        provider: resolved.provider,
        transport: resolved.transport,
        model: resolved.model,
        voice: resolved.voice,
        sample_rate_in_hz: ferryx_hub::live_voice::LIVE_VOICE_IN_SAMPLE_RATE_HZ,
        sample_rate_out_hz: ferryx_hub::live_voice::LIVE_VOICE_OUT_SAMPLE_RATE_HZ,
        thread_id,
        pending_decision_count,
        sdp_answer: None,
        ws_url: Some(ws_url),
    })
}

/// Stops an active desktop Live Voice V2 session.
pub async fn voice_live_stop(session_id: String) -> Result<bool, IpcError> {
    Ok(desktop_live_registry().stop(session_id.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ready_surface_has_no_reason() {
        assert_eq!(unavailability(true, true, true, true), None);
    }

    #[test]
    fn each_unready_state_names_its_own_fix() {
        let missing_build = unavailability(false, true, true, true).unwrap();
        assert!(missing_build.contains("no speech support"));

        let switched_off = unavailability(true, false, true, true).unwrap();
        assert!(switched_off.contains("OMON_VOICE_ENABLED"));

        let no_key = unavailability(true, true, false, false).unwrap();
        assert!(no_key.contains("OPENAI_API_KEY"));

        // The Discord wording must never reach this surface.
        for reason in [missing_build, switched_off, no_key] {
            assert!(!reason.contains("Discord"), "{reason}");
        }
    }

    #[test]
    fn a_half_configured_endpoint_still_reports_the_key() {
        assert!(unavailability(true, true, false, false).is_some());
    }

    #[test]
    fn a_codex_sign_in_alone_makes_dictation_available() {
        assert_eq!(unavailability(true, true, false, true), None);
        assert_eq!(unavailability(true, true, true, false), None);
    }

    /// The env var is a race with any other test that reads the hub env file, so this test only
    /// asserts the precedence rule it owns: an explicit off switches a keyless machine off too.
    #[test]
    fn an_explicit_off_switches_voice_off_without_a_key() {
        let settings = ferryx_hub::voice::VoiceSettings::from_lookup(&|name| match name {
            "OMON_VOICE_ENABLED" => Some("0".into()),
            _ => None,
        });
        assert!(!settings.enabled());
        // With no key and no sign-in the reason is the key, not a stale "switched off" line.
        assert!(unavailability(true, false, false, false)
            .unwrap()
            .contains("OMON_VOICE_ENABLED"));
    }

    #[test]
    fn spoken_replies_need_only_the_codex_sign_in() {
        let no_login = speak_unavailability(true, true, false).unwrap();
        assert!(no_login.contains("codex login"));
        assert!(!no_login.contains("OPENAI_API_KEY"));
        assert_eq!(speak_unavailability(true, true, true), None);
        assert!(speak_unavailability(false, true, true).is_some());
        assert!(speak_unavailability(true, false, true).is_some());
    }

    #[test]
    fn short_speech_is_unchanged() {
        assert_eq!(clip_for_speech("Done.", 600), "Done.");
    }

    #[test]
    fn long_speech_clips_at_a_sentence_end() {
        let text = "The worker finished the first requirement. The second one is still running.";
        let clipped = clip_for_speech(text, 45);
        assert_eq!(clipped, "The worker finished the first requirement.");
        assert!(!clipped.ends_with(' '));
    }

    #[test]
    fn speech_without_a_sentence_end_clips_at_a_word() {
        let clipped = clip_for_speech("alpha beta gamma delta", 12);
        assert_eq!(clipped, "alpha beta");
    }

    #[test]
    fn a_single_long_word_is_hard_cut() {
        assert_eq!(clip_for_speech("abcdefghijklmnop", 5), "abcde");
    }

    #[test]
    fn clipping_counts_characters_not_bytes() {
        let clipped = clip_for_speech("한국어 문장입니다. 두 번째 문장입니다.", 12);
        assert!(clipped.chars().count() <= 12);
        assert_eq!(clipped, "한국어 문장입니다.");
    }

    #[test]
    fn a_non_wav_upload_is_refused() {
        let error =
            decode_wav(&STANDARD.encode(b"not a wave file at all, definitely not")).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::Custom(INPUT_INVALID.to_owned()));
    }

    #[test]
    fn a_truncated_wav_header_is_refused() {
        let error = decode_wav(&STANDARD.encode(b"RIFF")).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::Custom(INPUT_INVALID.to_owned()));
    }

    #[test]
    fn invalid_base64_is_refused() {
        let error = decode_wav("!!!not base64!!!").unwrap_err();
        assert_eq!(error.code, IpcErrorCode::Custom(INPUT_INVALID.to_owned()));
    }

    #[test]
    fn an_oversize_upload_is_refused_before_decoding() {
        let huge = "A".repeat(MAX_WAV_BYTES / 3 * 4 + 8);
        let error = decode_wav(&huge).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::Custom(INPUT_INVALID.to_owned()));
        assert!(error.message.contains("larger than"));
    }

    #[test]
    fn a_real_wav_header_passes() {
        let wav = ferryx_hub::voice::pcm_to_wav(24_000, 1, &[0, 1, -1, 2]).unwrap();
        let decoded = decode_wav(&STANDARD.encode(&wav)).unwrap();
        assert_eq!(decoded, wav);
    }

    #[test]
    fn constant_time_eq_compares_bytes_accurately() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn desktop_live_registry_bounds_sessions_and_signals_stop() {
        let reg = DesktopLiveSessionRegistry::new();
        let mut rxs = Vec::new();
        for idx in 0..MAX_DESKTOP_LIVE_SESSIONS {
            let (tx, rx) = tokio::sync::watch::channel(false);
            reg.insert(format!("desk-{idx}"), tx).expect("slot free");
            rxs.push(rx);
        }
        let (extra_tx, _) = tokio::sync::watch::channel(false);
        assert!(reg.insert("desk-overflow".into(), extra_tx).is_err());
        assert!(reg.stop("desk-0"));
        assert!(*rxs[0].borrow());
        assert!(!reg.stop("desk-0"));
    }

    #[tokio::test]
    async fn live_voice_set_provider_key_rejects_unknown_provider() {
        let err = voice_live_set_provider_key("unknown".into(), "sk-x".into())
            .await
            .unwrap_err();
        assert_eq!(err.code, IpcErrorCode::InvalidArgument);
    }

    #[tokio::test]
    async fn live_voice_set_settings_rejects_unknown_provider() {
        let err = voice_live_set_settings("bogus".into(), None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, IpcErrorCode::InvalidArgument);
    }
}
