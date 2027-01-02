//! BYOK/BYO harness registry, Supervisor Chat history, MCP server/client, tools, and browser bridge.
#![deny(clippy::print_stdout)]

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
#[allow(unused_imports)]
pub(crate) use ferryx_hub_engine::{
    autonomy, chat, chat_gate, commitments, config, control, cron, cron_exec, cron_pin,
    cron_presets, cron_remediate, fleet, goals, inbox, inbox_cards, inbox_mail, inbox_prefilter,
    inbox_sources, inbox_watch, judge, lane_pr_sync, lane_settle, lanes, ledger, mail_brief,
    mirror, outages, outbound_rate, outbound_redact, owner_alert, owner_directives, paired_lane,
    report_adoption, report_feedback, report_gate, report_mutation, report_rules, schedule,
    secretary, security, sessions, spend_guard, supervisor, trackers, usage, HubConfig,
};
#[allow(unused_imports)]
pub(crate) use ferryx_hub_sync::sync;

pub mod browser;
pub mod browser_bridge;
pub mod browser_exec;
pub mod harness;
pub mod mcp;
pub mod mcp_client;
pub mod rd_bridge;
pub mod supervisor_chat;
pub mod tools;
