pub use ferryx_hub_supervisor::chat::*;

pub mod approval;
pub mod buttons;
pub mod claims;
pub mod commands;
pub mod debounce;
pub mod discord;
pub mod discord_supervisor;
pub mod intake;
#[cfg(any(test, feature = "test-support"))]
pub mod memory_adapter;
pub mod notice_reply;
#[cfg(feature = "hub-slack")]
pub mod report_claims;
pub mod slack;
#[cfg(feature = "hub-slack")]
pub mod slack_backfill;
#[cfg(feature = "hub-slack")]
pub mod slack_ingress;
pub mod slack_lead;
#[cfg(feature = "hub-slack")]
pub mod slack_supervisor;
pub mod slack_transport;
#[cfg(feature = "hub-slack")]
pub mod slack_turn;
#[cfg(feature = "hub-slack")]
pub mod slack_web;
pub mod slash;
#[cfg(any(test, feature = "test-support"))]
pub mod submitting_engine;
pub mod telegram;
#[cfg(feature = "hub-slack")]
pub mod turn_approval;
#[cfg(feature = "hub-slack")]
pub mod turn_status;
pub mod work_tools;

/// Every messenger of this build, the home platform of a hub that names none first.
pub static ADAPTERS: &[&dyn adapter::ChannelAdapter] = &[
    &slack_transport::SlackChannel,
    &discord::DiscordAdapter,
    &telegram::TelegramAdapter,
    #[cfg(any(test, feature = "test-support"))]
    &memory_adapter::MemoryAdapter,
];
