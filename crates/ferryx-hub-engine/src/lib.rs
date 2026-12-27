//! Core hub domain engine: supervisor, lanes, chat adapters, reporting, inbox, secretary, and cron.
#![deny(clippy::print_stdout)]

pub use ferryx_hub_policy::*;
#[cfg(feature = "hub-voice")]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{codex_speech, realtime_speech};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{discord_surface, live_voice, voice, voice_pcm};

pub mod chat;
pub mod control;
pub mod cron_exec;
pub mod cron_pin;
pub mod cron_remediate;
#[cfg(feature = "hub-discord")]
pub mod discord_voice;
pub mod fleet;
pub mod goals;
pub mod inbox;
pub mod inbox_cards;
pub mod inbox_watch;
pub mod lane_pr_sync;
pub mod lane_settle;
pub mod lanes;
pub mod paired_lane;
pub mod report_adoption;
pub mod report_mutation;
pub mod schedule;
pub mod secretary;
pub mod sessions;
pub mod supervisor;
pub mod voice_session;

