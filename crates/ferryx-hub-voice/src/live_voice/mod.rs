//! Ferryx Live Voice V2: provider-neutral settings, capability resolution, prompts, tools,
//! and full-duplex provider sessions (OpenAI Realtime, Gemini Live, Codex Realtime).
//!
//! Contract types, settings, prompts, tool schemas, and PCM resampling always compile so every
//! build can inspect capabilities and share wire types. Network adapters (`gemini`, `openai`)
//! compile behind `#[cfg(feature = "hub-voice")]`.

pub mod session;
pub mod tools;
pub mod types;

#[cfg(feature = "hub-voice")]
pub mod gemini;
#[cfg(feature = "hub-voice")]
pub mod openai;

#[cfg(test)]
mod tests;

pub use types::*;

use std::collections::BTreeMap;
use std::fmt;

pub const ENV_OPENAI_API_KEY: &str = "OPENAI_API_KEY";
pub const ENV_GEMINI_API_KEY: &str = "GEMINI_API_KEY";
pub const ENV_GOOGLE_API_KEY: &str = "GOOGLE_API_KEY";
pub const ENV_LIVE_VOICE_PROVIDER: &str = "FERRYX_LIVE_VOICE_PROVIDER";
pub const ENV_LIVE_VOICE_VOICE: &str = "FERRYX_LIVE_VOICE_VOICE";
pub const ENV_LIVE_VOICE_MODEL: &str = "FERRYX_LIVE_VOICE_MODEL";
pub const ENV_GEMINI_LIVE_MODEL: &str = "GEMINI_LIVE_MODEL";
pub const ENV_OMON_REALTIME_MODEL: &str = "OMON_REALTIME_MODEL";

pub const OPENAI_LIVE_VOICES: &[&str] = &[
    "marin", "cedar", "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse",
];
pub const GEMINI_LIVE_VOICES: &[&str] = &[
    "Kore", "Puck", "Charon", "Fenrir", "Aoede", "Leda", "Orus", "Zephyr",
];
pub const CODEX_LIVE_VOICES: &[&str] = &[
    "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse",
];

/// Server-side credentials resolved for a live voice session. Never serialized or logged.
#[derive(Clone)]
pub enum LiveVoiceCredentials {
    OpenaiApiKey(String),
    GeminiApiKey(String),
    CodexOAuth {
        access_token: String,
        account_id: Option<String>,
    },
}

impl fmt::Debug for LiveVoiceCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenaiApiKey(_) => f.write_str("LiveVoiceCredentials::OpenaiApiKey(<redacted>)"),
            Self::GeminiApiKey(_) => f.write_str("LiveVoiceCredentials::GeminiApiKey(<redacted>)"),
            Self::CodexOAuth { account_id, .. } => f
                .debug_struct("LiveVoiceCredentials::CodexOAuth")
                .field("access_token", &"<redacted>")
                .field("account_id", &account_id.as_ref().map(|_| "<present>"))
                .finish(),
        }
    }
}

/// Configuration resolution error, split between unavailable provider vs invalid request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveVoiceConfigError {
    Unavailable(String),
    InvalidRequest(String),
}

impl LiveVoiceConfigError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "VOICE_UNAVAILABLE",
            Self::InvalidRequest(_) => "VOICE_INPUT_INVALID",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Unavailable(msg) | Self::InvalidRequest(msg) => msg,
        }
    }
}

impl fmt::Display for LiveVoiceConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LiveVoiceConfigError {}

/// Fully resolved provider, transport, model, voice, and server-side credentials for one call.
#[derive(Debug, Clone)]
pub struct ResolvedLiveVoiceSession {
    pub provider: LiveVoiceProvider,
    pub transport: LiveVoiceTransport,
    pub model: String,
    pub voice: String,
    pub credentials: LiveVoiceCredentials,
}

/// Whether a local Codex OAuth login is available on this machine.
#[cfg(feature = "hub-voice")]
pub fn codex_available() -> bool {
    crate::codex_speech::available()
}

/// Always false when `hub-voice` is not compiled in.
#[cfg(not(feature = "hub-voice"))]
pub fn codex_available() -> bool {
    false
}

#[cfg(feature = "hub-voice")]
fn codex_login_tuple() -> Option<(String, Option<String>)> {
    crate::codex_speech::login().map(|login| {
        (
            login.access_token().to_owned(),
            login.account_id().map(str::to_owned),
        )
    })
}

#[cfg(not(feature = "hub-voice"))]
fn codex_login_tuple() -> Option<(String, Option<String>)> {
    None
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn lookup_setting(
    key: &str,
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    non_empty(file_env.get(key).cloned()).or_else(|| non_empty(process_env(key)))
}

fn lookup_secret(
    keys: &[&str],
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, LiveVoiceKeySource)> {
    for key in keys {
        if let Some(value) = non_empty(file_env.get(*key).cloned()) {
            return Some((value, LiveVoiceKeySource::File));
        }
    }
    for key in keys {
        if let Some(value) = non_empty(process_env(key)) {
            return Some((value, LiveVoiceKeySource::Environment));
        }
    }
    None
}

/// Resolves the OpenAI API key source without exposing the secret.
pub fn openai_key_source_from(
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> Option<LiveVoiceKeySource> {
    lookup_secret(&[ENV_OPENAI_API_KEY], file_env, process_env).map(|(_, source)| source)
}

/// Resolves the Gemini API key source (`GEMINI_API_KEY` or `GOOGLE_API_KEY`) without exposing it.
pub fn gemini_key_source_from(
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> Option<LiveVoiceKeySource> {
    lookup_secret(
        &[ENV_GEMINI_API_KEY, ENV_GOOGLE_API_KEY],
        file_env,
        process_env,
    )
    .map(|(_, source)| source)
}

/// Reads the live voice settings snapshot from explicit env maps.
pub fn settings_snapshot_from(
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> LiveVoiceSettingsSnapshot {
    let provider = lookup_setting(ENV_LIVE_VOICE_PROVIDER, file_env, process_env)
        .and_then(|raw| LiveVoiceProviderPreference::parse(&raw))
        .unwrap_or_default();
    let voice = lookup_setting(ENV_LIVE_VOICE_VOICE, file_env, process_env);
    let model = lookup_setting(ENV_LIVE_VOICE_MODEL, file_env, process_env);
    LiveVoiceSettingsSnapshot {
        provider,
        voice,
        model,
    }
}

/// Reads the live voice settings snapshot from the live hub env file + process env.
pub fn settings_snapshot() -> LiveVoiceSettingsSnapshot {
    let file = crate::hub_env::read_file_env();
    settings_snapshot_from(&file, &|key| std::env::var(key).ok())
}

fn model_compatible_with_provider(model: &str, provider: LiveVoiceProvider) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let looks_gemini = lower.starts_with("gemini") || lower.starts_with("models/gemini");
    match provider {
        LiveVoiceProvider::Gemini => looks_gemini,
        LiveVoiceProvider::Openai | LiveVoiceProvider::Codex => !looks_gemini,
    }
}

fn voice_in_provider_list(voice: &str, provider: LiveVoiceProvider) -> bool {
    let list = provider_voices(provider);
    list.iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(voice.trim()))
}

pub fn provider_voices(provider: LiveVoiceProvider) -> &'static [&'static str] {
    match provider {
        LiveVoiceProvider::Openai => OPENAI_LIVE_VOICES,
        LiveVoiceProvider::Gemini => GEMINI_LIVE_VOICES,
        LiveVoiceProvider::Codex => CODEX_LIVE_VOICES,
    }
}

pub fn provider_default_voice(provider: LiveVoiceProvider) -> &'static str {
    match provider {
        LiveVoiceProvider::Openai => DEFAULT_OPENAI_LIVE_VOICE,
        LiveVoiceProvider::Gemini => DEFAULT_GEMINI_LIVE_VOICE,
        LiveVoiceProvider::Codex => DEFAULT_CODEX_LIVE_VOICE,
    }
}

pub fn provider_default_model(provider: LiveVoiceProvider) -> &'static str {
    match provider {
        LiveVoiceProvider::Openai => DEFAULT_OPENAI_LIVE_MODEL,
        LiveVoiceProvider::Gemini => DEFAULT_GEMINI_LIVE_MODEL,
        LiveVoiceProvider::Codex => DEFAULT_CODEX_LIVE_MODEL,
    }
}

fn resolve_provider_model(
    provider: LiveVoiceProvider,
    explicit_model: Option<&str>,
    settings: &LiveVoiceSettingsSnapshot,
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> String {
    if let Some(model) = explicit_model
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return model.to_owned();
    }
    if let Some(saved_model) = settings.model.as_deref() {
        let provider_matches_saved = matches!(
            (settings.provider, provider),
            (
                LiveVoiceProviderPreference::Openai,
                LiveVoiceProvider::Openai
            ) | (
                LiveVoiceProviderPreference::Gemini,
                LiveVoiceProvider::Gemini
            ) | (LiveVoiceProviderPreference::Codex, LiveVoiceProvider::Codex)
        );
        if provider_matches_saved
            || (settings.provider == LiveVoiceProviderPreference::Auto
                && model_compatible_with_provider(saved_model, provider))
        {
            return saved_model.to_owned();
        }
    }
    match provider {
        LiveVoiceProvider::Gemini => lookup_setting(ENV_GEMINI_LIVE_MODEL, file_env, process_env)
            .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.to_owned()),
        LiveVoiceProvider::Openai => lookup_setting(ENV_OMON_REALTIME_MODEL, file_env, process_env)
            .unwrap_or_else(|| DEFAULT_OPENAI_LIVE_MODEL.to_owned()),
        LiveVoiceProvider::Codex => lookup_setting(ENV_OMON_REALTIME_MODEL, file_env, process_env)
            .unwrap_or_else(|| DEFAULT_CODEX_LIVE_MODEL.to_owned()),
    }
}

fn resolve_provider_voice(
    provider: LiveVoiceProvider,
    explicit_voice: Option<&str>,
    settings: &LiveVoiceSettingsSnapshot,
) -> String {
    if let Some(voice) = explicit_voice
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return voice.to_owned();
    }
    if let Some(saved_voice) = settings.voice.as_deref() {
        let provider_matches_saved = matches!(
            (settings.provider, provider),
            (
                LiveVoiceProviderPreference::Openai,
                LiveVoiceProvider::Openai
            ) | (
                LiveVoiceProviderPreference::Gemini,
                LiveVoiceProvider::Gemini
            ) | (LiveVoiceProviderPreference::Codex, LiveVoiceProvider::Codex)
        );
        if provider_matches_saved || voice_in_provider_list(saved_voice, provider) {
            return saved_voice.to_owned();
        }
    }
    provider_default_voice(provider).to_owned()
}

/// Pure capability resolver taking explicit env snapshots and build/codex flags.
pub fn resolve_capabilities_from(
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
    codex_is_available: bool,
    voice_built: bool,
) -> LiveVoiceCapabilities {
    let settings = settings_snapshot_from(file_env, process_env);
    let openai_source = openai_key_source_from(file_env, process_env);
    let gemini_source = gemini_key_source_from(file_env, process_env);
    let codex_source = codex_is_available.then_some(LiveVoiceKeySource::Codex);

    let openai_available = voice_built && openai_source.is_some();
    let gemini_available = voice_built && gemini_source.is_some();
    let codex_ready = voice_built && codex_source.is_some();

    let providers = vec![
        LiveVoiceProviderCapability {
            provider: LiveVoiceProvider::Openai,
            available: openai_available,
            source: openai_source,
            model: resolve_provider_model(
                LiveVoiceProvider::Openai,
                None,
                &settings,
                file_env,
                process_env,
            ),
            default_voice: resolve_provider_voice(LiveVoiceProvider::Openai, None, &settings),
            voices: OPENAI_LIVE_VOICES.iter().map(|s| (*s).to_owned()).collect(),
            transports: vec![LiveVoiceTransport::OpenaiWebrtc, LiveVoiceTransport::PcmWs],
        },
        LiveVoiceProviderCapability {
            provider: LiveVoiceProvider::Gemini,
            available: gemini_available,
            source: gemini_source,
            model: resolve_provider_model(
                LiveVoiceProvider::Gemini,
                None,
                &settings,
                file_env,
                process_env,
            ),
            default_voice: resolve_provider_voice(LiveVoiceProvider::Gemini, None, &settings),
            voices: GEMINI_LIVE_VOICES.iter().map(|s| (*s).to_owned()).collect(),
            transports: vec![LiveVoiceTransport::PcmWs],
        },
        LiveVoiceProviderCapability {
            provider: LiveVoiceProvider::Codex,
            available: codex_ready,
            source: codex_source,
            model: resolve_provider_model(
                LiveVoiceProvider::Codex,
                None,
                &settings,
                file_env,
                process_env,
            ),
            default_voice: resolve_provider_voice(LiveVoiceProvider::Codex, None, &settings),
            voices: CODEX_LIVE_VOICES.iter().map(|s| (*s).to_owned()).collect(),
            transports: vec![LiveVoiceTransport::PcmWs],
        },
    ];

    let auto_pick = || -> Option<LiveVoiceProvider> {
        if openai_available {
            Some(LiveVoiceProvider::Openai)
        } else if gemini_available {
            Some(LiveVoiceProvider::Gemini)
        } else if codex_ready {
            Some(LiveVoiceProvider::Codex)
        } else {
            None
        }
    };

    let default_provider = match settings.provider {
        LiveVoiceProviderPreference::Auto => auto_pick(),
        LiveVoiceProviderPreference::Openai => {
            if openai_available {
                Some(LiveVoiceProvider::Openai)
            } else {
                auto_pick()
            }
        }
        LiveVoiceProviderPreference::Gemini => {
            if gemini_available {
                Some(LiveVoiceProvider::Gemini)
            } else {
                auto_pick()
            }
        }
        LiveVoiceProviderPreference::Codex => {
            if codex_ready {
                Some(LiveVoiceProvider::Codex)
            } else {
                auto_pick()
            }
        }
    };

    LiveVoiceCapabilities {
        available: default_provider.is_some(),
        default_provider,
        providers,
        settings,
    }
}

/// Reads live voice capabilities from the current machine's hub env file, process env, and Codex login.
pub fn capabilities() -> LiveVoiceCapabilities {
    let file = crate::hub_env::read_file_env();
    resolve_capabilities_from(
        &file,
        &|key| std::env::var(key).ok(),
        codex_available(),
        cfg!(feature = "hub-voice"),
    )
}

/// Pure session resolver selecting provider, credentials, model, voice, and validating transport.
pub fn resolve_session_from(
    request: &LiveVoiceSessionStartRequest,
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
    codex_login: Option<(String, Option<String>)>,
    voice_built: bool,
) -> Result<ResolvedLiveVoiceSession, LiveVoiceConfigError> {
    if !voice_built {
        return Err(LiveVoiceConfigError::Unavailable(
            "This build has no live voice support compiled in (`hub-voice` feature disabled)."
                .to_owned(),
        ));
    }

    let settings = settings_snapshot_from(file_env, process_env);
    let openai_key = lookup_secret(&[ENV_OPENAI_API_KEY], file_env, process_env).map(|(k, _)| k);
    let gemini_key = lookup_secret(
        &[ENV_GEMINI_API_KEY, ENV_GOOGLE_API_KEY],
        file_env,
        process_env,
    )
    .map(|(k, _)| k);

    let effective_pref = request.provider.unwrap_or(settings.provider);

    let (provider, credentials) = match effective_pref {
        LiveVoiceProviderPreference::Auto => {
            if let Some(key) = openai_key {
                (
                    LiveVoiceProvider::Openai,
                    LiveVoiceCredentials::OpenaiApiKey(key),
                )
            } else if let Some(key) = gemini_key {
                (
                    LiveVoiceProvider::Gemini,
                    LiveVoiceCredentials::GeminiApiKey(key),
                )
            } else if let Some((access_token, account_id)) = codex_login {
                (
                    LiveVoiceProvider::Codex,
                    LiveVoiceCredentials::CodexOAuth {
                        access_token,
                        account_id,
                    },
                )
            } else {
                return Err(LiveVoiceConfigError::Unavailable(
                    "No live voice provider is configured. Set OPENAI_API_KEY, GEMINI_API_KEY, or run `codex login`."
                        .to_owned(),
                ));
            }
        }
        LiveVoiceProviderPreference::Openai => {
            let key = openai_key.ok_or_else(|| {
                LiveVoiceConfigError::Unavailable(
                    "OpenAI live voice requires OPENAI_API_KEY.".to_owned(),
                )
            })?;
            (
                LiveVoiceProvider::Openai,
                LiveVoiceCredentials::OpenaiApiKey(key),
            )
        }
        LiveVoiceProviderPreference::Gemini => {
            let key = gemini_key.ok_or_else(|| {
                LiveVoiceConfigError::Unavailable(
                    "Gemini live voice requires GEMINI_API_KEY (or GOOGLE_API_KEY).".to_owned(),
                )
            })?;
            (
                LiveVoiceProvider::Gemini,
                LiveVoiceCredentials::GeminiApiKey(key),
            )
        }
        LiveVoiceProviderPreference::Codex => {
            let (access_token, account_id) = codex_login.ok_or_else(|| {
                LiveVoiceConfigError::Unavailable(
                    "Codex live voice requires an active `codex login` OAuth session.".to_owned(),
                )
            })?;
            (
                LiveVoiceProvider::Codex,
                LiveVoiceCredentials::CodexOAuth {
                    access_token,
                    account_id,
                },
            )
        }
    };

    if request.transport == LiveVoiceTransport::OpenaiWebrtc {
        if provider != LiveVoiceProvider::Openai {
            return Err(LiveVoiceConfigError::InvalidRequest(format!(
                "OpenAI WebRTC transport is only supported for the `openai` provider, not `{}`.",
                provider.as_str()
            )));
        }
        if request
            .sdp_offer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            return Err(LiveVoiceConfigError::InvalidRequest(
                "OpenAI WebRTC transport requires a non-empty `sdpOffer`.".to_owned(),
            ));
        }
    }

    let model = resolve_provider_model(
        provider,
        request.model.as_deref(),
        &settings,
        file_env,
        process_env,
    );
    let voice = resolve_provider_voice(provider, request.voice.as_deref(), &settings);

    Ok(ResolvedLiveVoiceSession {
        provider,
        transport: request.transport,
        model,
        voice,
        credentials,
    })
}

/// Resolves a live voice session request against the current machine's env and Codex login.
pub fn resolve_session(
    request: &LiveVoiceSessionStartRequest,
) -> Result<ResolvedLiveVoiceSession, LiveVoiceConfigError> {
    let file = crate::hub_env::read_file_env();
    resolve_session_from(
        request,
        &file,
        &|key| std::env::var(key).ok(),
        codex_login_tuple(),
        cfg!(feature = "hub-voice"),
    )
}

/// Upsamples 16 kHz mono signed PCM16 LE bytes to 24 kHz mono signed PCM16 LE bytes
/// using exact 2:3 linear interpolation. Trailing odd bytes are ignored.
pub fn resample_pcm16_16k_to_24k(pcm16_le: &[u8]) -> Vec<u8> {
    let sample_count = pcm16_le.len() / 2;
    if sample_count == 0 {
        return Vec::new();
    }
    let mut samples = Vec::with_capacity(sample_count);
    for pair in pcm16_le.chunks_exact(2) {
        samples.push(i16::from_le_bytes([pair[0], pair[1]]));
    }

    let out_samples = (sample_count * 3).div_ceil(2);
    let mut out = Vec::with_capacity(out_samples * 2);
    for out_idx in 0..out_samples {
        let num = out_idx * 2;
        let idx = num / 3;
        let rem = num % 3;
        let s0 = i32::from(samples[idx]);
        let s1 = i32::from(samples.get(idx + 1).copied().unwrap_or(samples[idx]));
        let interpolated = match rem {
            0 => s0,
            1 => (2 * s0 + s1) / 3,
            _ => (s0 + 2 * s1) / 3,
        };
        let clamped = interpolated.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

/// Percent-encodes a query parameter value (RFC 3986 unreserved characters pass through).
pub fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
