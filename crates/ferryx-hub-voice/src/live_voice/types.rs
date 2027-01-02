//! Shared wire contracts for Ferryx Live Voice V2 (OpenAI Realtime, Gemini Live, Codex Realtime).
//!
//! Frozen in Wave 0 so host, mobile Rust bridge, iOS CarPlay, Android Auto, and Web/Tauri UI
//! share one exact JSON/WebSocket schema.

use serde::{Deserialize, Serialize};

pub const LIVE_VOICE_IN_SAMPLE_RATE_HZ: u32 = 16_000;
pub const LIVE_VOICE_OUT_SAMPLE_RATE_HZ: u32 = 24_000;
pub const LIVE_VOICE_CHANNELS: u16 = 1;
pub const LIVE_VOICE_MAX_PCM_FRAME_BYTES: usize = 64 * 1024;
pub const LIVE_VOICE_MAX_TEXT_BYTES: usize = 16 * 1024;

pub const DEFAULT_OPENAI_LIVE_MODEL: &str = "gpt-realtime";
pub const DEFAULT_OPENAI_LIVE_VOICE: &str = "marin";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "gemini-2.5-flash-native-audio-preview-12-2025";
pub const DEFAULT_GEMINI_LIVE_VOICE: &str = "Kore";
pub const DEFAULT_CODEX_LIVE_MODEL: &str = "gpt-realtime-1.5";
pub const DEFAULT_CODEX_LIVE_VOICE: &str = "alloy";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveVoiceProvider {
    Openai,
    Gemini,
    Codex,
}

impl LiveVoiceProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Codex => "codex",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" | "gpt" | "gpt_live" | "gpt-live" => Some(Self::Openai),
            "gemini" | "google" | "gemini_live" | "gemini-live" => Some(Self::Gemini),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveVoiceProviderPreference {
    #[default]
    Auto,
    Openai,
    Gemini,
    Codex,
}

impl LiveVoiceProviderPreference {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "openai" => Some(Self::Openai),
            "gemini" | "google" => Some(Self::Gemini),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Openai => "openai",
            Self::Gemini => "gemini",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveVoiceTransport {
    #[default]
    PcmWs,
    OpenaiWebrtc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveVoiceKeySource {
    File,
    Environment,
    Codex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceProviderCapability {
    pub provider: LiveVoiceProvider,
    pub available: bool,
    pub source: Option<LiveVoiceKeySource>,
    pub model: String,
    pub default_voice: String,
    pub voices: Vec<String>,
    pub transports: Vec<LiveVoiceTransport>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceSettingsSnapshot {
    pub provider: LiveVoiceProviderPreference,
    pub voice: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceCapabilities {
    pub available: bool,
    pub default_provider: Option<LiveVoiceProvider>,
    pub providers: Vec<LiveVoiceProviderCapability>,
    pub settings: LiveVoiceSettingsSnapshot,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceSessionStartRequest {
    #[serde(default)]
    pub provider: Option<LiveVoiceProviderPreference>,
    #[serde(default)]
    pub transport: LiveVoiceTransport,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub thread_title: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub sdp_offer: Option<String>,
    #[serde(default = "default_true")]
    pub include_pending_decisions: bool,
    #[serde(default)]
    pub active_session_ref: Option<String>,
    #[serde(default)]
    pub active_session_title: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceSessionStartResponse {
    pub session_id: String,
    pub provider: LiveVoiceProvider,
    pub transport: LiveVoiceTransport,
    pub model: String,
    pub voice: String,
    pub sample_rate_in_hz: u32,
    pub sample_rate_out_hz: u32,
    pub thread_id: Option<String>,
    pub pending_decision_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp_answer: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveVoiceState {
    Listening,
    Thinking,
    Speaking,
    Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveVoiceCaptionRole {
    User,
    Assistant,
}

/// Text JSON frames sent from client to host over `/api/v1/voice/live/{sessionId}`.
/// Binary frames on the same WebSocket carry 16 kHz mono signed PCM16 LE audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveVoiceClientEvent {
    TypedText {
        text: String,
    },
    BargeIn,
    Stop {
        #[serde(default)]
        reason: Option<String>,
    },
}

/// Text JSON frames sent from host to client over `/api/v1/voice/live/{sessionId}`.
/// Binary frames on the same WebSocket carry 24 kHz mono signed PCM16 LE audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveVoiceServerEvent {
    Ready {
        #[serde(rename = "sessionId")]
        session_id: String,
        provider: LiveVoiceProvider,
        #[serde(rename = "sampleRateInHz")]
        sample_rate_in_hz: u32,
        #[serde(rename = "sampleRateOutHz")]
        sample_rate_out_hz: u32,
        #[serde(rename = "pendingDecisionCount")]
        pending_decision_count: usize,
    },
    StateChanged {
        state: LiveVoiceState,
    },
    CaptionDelta {
        role: LiveVoiceCaptionRole,
        #[serde(rename = "itemId")]
        item_id: String,
        delta: String,
    },
    CaptionDone {
        role: LiveVoiceCaptionRole,
        #[serde(rename = "itemId")]
        item_id: String,
        text: String,
    },
    BargeInAck,
    ToolStatus {
        name: String,
        summary: String,
    },
    DecisionResolved {
        #[serde(rename = "sessionRef")]
        session_ref: String,
        #[serde(rename = "promptId")]
        prompt_id: String,
        #[serde(rename = "optionIndex")]
        option_index: usize,
    },
    Error {
        code: String,
        message: String,
    },
    Closed {
        reason: String,
    },
}

/// Initial turn context loaded by the host before starting a live provider session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceHistoryItem {
    pub role: LiveVoiceCaptionRole,
    pub text: String,
}

/// Pending approval / permission / question summary injected into the live voice context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoicePendingDecision {
    pub session_ref: String,
    pub title: String,
    pub kind: String,
    pub question: String,
    pub command: Option<String>,
    pub prompt_id: String,
    pub screen_revision: Option<String>,
    pub options: Vec<String>,
}

/// Active terminal/chat tab context injected into the live voice system instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceActiveSessionContext {
    pub session_ref: String,
    pub title: Option<String>,
}

/// Summary of an active coding/terminal session returned by `list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveVoiceSessionSummary {
    pub session_ref: String,
    pub title: String,
    pub state: String,
    pub host_label: Option<String>,
    pub agent: Option<String>,
}
