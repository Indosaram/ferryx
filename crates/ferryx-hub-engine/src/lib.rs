//! Core hub domain engine: supervisor, lanes, chat adapters, reporting, inbox, secretary, and cron.
#![deny(clippy::print_stdout)]

#[cfg(any(test, feature = "test-support"))]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::test_dirs;
#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::{
    account_routing, agent_backend, agent_control, archive, chat_stream, child_env, clock, context, control_state,
    effect, engine_children, error, holder, hub_env, lane_state, locale, memory, meta,
    model_policy, process, request_failure, running_bot, runs, runtime_signals, ssrf, storage,
    supervisor_home, table_image, text_guard, tool_exec, tracker, vault_pass, webhooks, HubError,
    Result,
};
#[cfg(feature = "hub-voice")]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{codex_speech, realtime_speech};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{discord_surface, live_voice, voice, voice_pcm};

pub mod autonomy;
pub mod chat;
pub mod commitments;
pub mod control;
pub mod cron;
pub mod cron_exec;
pub mod cron_pin;
pub mod cron_presets;
pub mod cron_remediate;
#[cfg(feature = "hub-discord")]
pub mod discord_voice;
pub mod fleet;
pub mod goals;
pub mod inbox;
pub mod inbox_cards;
pub mod inbox_mail;
pub mod inbox_prefilter;
pub mod inbox_sources;
pub mod inbox_watch;
pub mod judge;
pub mod lane_pr_sync;
pub mod lane_settle;
pub mod lanes;
pub mod ledger;
pub mod mail_brief;
pub mod outages;
pub mod outbound_rate;
pub mod owner_alert;
pub mod owner_directives;
pub mod paired_lane;
pub mod report_adoption;
pub mod report_feedback;
pub mod report_gate;
pub mod report_mutation;
pub mod report_rules;
pub mod schedule;
pub mod secretary;
pub mod security;
pub mod sessions;
pub mod spend_guard;
pub mod supervisor;
pub mod usage;
pub mod voice_session;

pub use ferryx_hub_core::config::{secret_from_env, HubConfig};
pub use ferryx_hub_core::{chat_gate, config, mirror, outbound_redact};
