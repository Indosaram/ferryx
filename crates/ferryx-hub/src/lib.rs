//! Ferryx hub facade. Re-exports the 7 layered `ferryx-hub-*` sub-crates under the canonical
//! `ferryx_hub::*` module paths so every downstream crate (`ferryx-hub-runtime`, `ferryx-daemon`,
//! `ferryx-cli`, `ferryx-agent-accounts`, `src-tauri`) compiles without path churn.
//!
//! Slack, Discord, and voice compile behind `hub-slack`, `hub-discord`, and `hub-voice`.
//! The connectors stay idle until a token or speech key is configured.
#![deny(clippy::print_stdout)]

// Layer 1: foundation (`ferryx-hub-core`)
pub use ferryx_hub_core::{
    account_routing, agent_control, child_env, context, effect, engine_children, error, holder,
    hub_env, locale, memory, meta, model_policy, running_bot, ssrf, storage, supervisor_home,
    table_image, tracker, vault_pass, webhooks, HubError, Result,
};

// Layer 2: voice & sync (`ferryx-hub-voice`, `ferryx-hub-sync`)
#[cfg(feature = "hub-voice")]
pub use ferryx_hub_voice::{codex_speech, realtime_speech};
pub use ferryx_hub_voice::{discord_surface, live_voice, local_stt, voice, voice_pcm};

pub mod sync {
    pub use ferryx_hub_http::sync_api as api;
    pub use ferryx_hub_sync::sync::*;
}

// Layer 3: core domain engine (`ferryx-hub-engine`)
#[cfg(feature = "hub-discord")]
pub use ferryx_hub_engine::discord_voice;
#[cfg(feature = "hub-discord")]
pub use ferryx_hub_engine::voice_session;
pub use ferryx_hub_engine::{
    autonomy, chat, chat_gate, commitments, config, control, cron, cron_exec, cron_pin,
    cron_presets, cron_remediate, fleet, goals, inbox, inbox_cards, inbox_mail, inbox_prefilter,
    inbox_sources, inbox_watch, install, judge, lane_pr_sync, lane_settle, ledger, mail_brief,
    mirror, outages, outbound_rate, outbound_redact, owner_alert, owner_directives, paired_lane,
    report_adoption, report_feedback, report_gate, report_mutation, report_rules, schedule,
    secret_from_env, secretary, security, spend_guard, supervisor, trackers, usage, HubConfig,
};

pub mod lanes {
    pub use ferryx_hub_engine::lanes::*;
    pub use ferryx_hub_http::lanes_lifecycle_api as lifecycle_api;
}

pub mod sessions {
    pub use ferryx_hub_engine::sessions::*;
    pub use ferryx_hub_http::sessions_omo_poll as omo_poll;
}

// Layer 4: checkpoint & agent (`ferryx-hub-checkpoint`, `ferryx-hub-agent`)
pub use ferryx_hub_agent::{browser, browser_bridge, mcp, mcp_client, tools};
pub use ferryx_hub_checkpoint::{adoption, checkpoint, checkpoint_import};

pub mod harness {
    pub use ferryx_hub_agent::harness::*;
    pub use ferryx_hub_http::harness_api as api;
}

pub mod supervisor_chat {
    pub use ferryx_hub_agent::supervisor_chat::*;
    pub use ferryx_hub_http::supervisor_chat_api as api;
}

// Layer 5: HTTP/API/lifecycle/hub (`ferryx-hub-http`)
pub use ferryx_hub_http::hub::Hub;
pub use ferryx_hub_http::{
    agent_api, dashboard_api, http, hub, import, lifecycle, readiness, retention,
};
