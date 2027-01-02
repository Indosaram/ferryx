//! Voice, PCM, Codex/Realtime speech, Discord surface helpers, and Live Voice V2.
#![deny(clippy::print_stdout)]

#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::{
    child_env, error, hub_env, locale, running_bot, ssrf, supervisor_home, text_guard, HubError,
    Result,
};

#[cfg(feature = "hub-voice")]
pub mod codex_speech;
pub mod discord_surface;
pub mod live_voice;
pub mod local_stt;
#[cfg(feature = "hub-voice")]
pub mod realtime_speech;
pub mod voice;
pub mod voice_pcm;
