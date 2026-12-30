pub use ferryx_hub_supervisor::chat::*;

pub mod approval;
pub mod buttons;
pub mod commands;
pub mod debounce;
pub mod discord;
pub mod discord_supervisor;
pub mod intake;
pub mod notice_reply;
#[cfg(feature = "hub-slack")]
pub mod report_claims;
#[cfg(feature = "hub-slack")]
pub mod retry_card;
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
pub mod telegram;
pub mod turn_signs;
#[cfg(feature = "hub-slack")]
pub mod turn_status;
pub mod work_tools;

/// Every messenger of this build, the home platform of a hub that names none first.
pub static ADAPTERS: &[&dyn adapter::ChannelAdapter] = &[
    &slack_transport::SlackChannel,
    &discord::DiscordAdapter,
    &telegram::TelegramAdapter,
];
