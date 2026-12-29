//! Messenger adapters (Slack, Discord, Telegram) and the owner's chat surfaces. Every module of
//! the lower crates is reachable here under the same path.
#![deny(clippy::print_stdout)]
#![recursion_limit = "256"]

pub use ferryx_hub_supervisor::*;
#[cfg(feature = "hub-voice")]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{codex_speech, realtime_speech};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{discord_surface, live_voice, voice, voice_pcm};

pub mod chat;
#[cfg(feature = "hub-discord")]
pub mod discord_voice;
pub mod ports;
pub mod report_adoption;
pub mod report_mutation;
#[cfg(feature = "hub-discord")]
pub mod voice_session;

/// The unit tests of this crate post through the real adapters, not the stand-ins.
#[cfg(test)]
#[ctor::ctor]
fn register_adapters_for_tests() {
    chat::adapter::register(chat::ADAPTERS);
}
