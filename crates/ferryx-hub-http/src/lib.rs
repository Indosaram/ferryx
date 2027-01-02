//! HTTP/WebSocket API, control socket, lifecycle, readiness, import, report mutation, and Hub.
#![deny(clippy::print_stdout)]

#[allow(unused_imports)]
pub(crate) use ferryx_hub_agent::{
    browser, browser_bridge, browser_exec, harness, mcp, mcp_client, supervisor_chat, tools,
};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_checkpoint::{adoption, checkpoint, checkpoint_import};
#[cfg(any(test, feature = "test-support"))]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::test_dirs;
#[allow(unused_imports)]
pub(crate) use ferryx_hub_core::{
    account_routing, agent_control, archive, chat_stream, child_env, context, control_state,
    effect, engine_children, error, holder, hub_env, lane_state, locale, memory, meta,
    model_policy, request_failure, running_bot, runs, runtime_signals, ssrf, storage,
    supervisor_home, table_image, text_guard, tool_exec, tracker, vault_pass, webhooks, HubError,
    Result,
};
#[cfg(feature = "hub-discord")]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_engine::discord_voice;
#[allow(unused_imports)]
pub(crate) use ferryx_hub_engine::{
    autonomy, chat, chat_gate, commitments, config, control, cron, cron_exec, cron_pin,
    cron_presets, cron_remediate, fleet, goals, inbox, inbox_cards, inbox_mail, inbox_prefilter,
    inbox_sources, inbox_watch, judge, lane_pr_sync, lane_settle, lanes, ledger, mail_brief,
    mirror, outages, outbound_rate, outbound_redact, owner_alert, owner_directives, paired_lane,
    report_adoption, report_feedback, report_gate, report_mutation, report_rules, schedule,
    secretary, security, sessions, spend_guard, supervisor, usage, HubConfig,
};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_sync::sync;
#[cfg(feature = "hub-voice")]
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{codex_speech, realtime_speech};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_voice::{discord_surface, live_voice, voice, voice_pcm};

pub mod agent_api;
pub mod browser_exec_api;
pub mod dashboard_api;
pub mod harness_api;
pub mod http;
pub mod hub;
pub mod import;
pub mod lanes_lifecycle_api;
pub mod lifecycle;
pub mod readiness;
pub mod retention;
pub mod sessions_omo_poll;
pub mod supervisor_chat_api;
pub mod sync_api;
