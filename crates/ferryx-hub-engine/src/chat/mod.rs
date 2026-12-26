pub mod adapter;
#[cfg(test)]
mod adapter_contract_tests;
pub mod approval;
pub mod buttons;
pub mod claims;
pub mod commands;
pub mod debounce;
pub mod discord;
pub mod discord_supervisor;
pub mod fence;
#[cfg(test)]
mod id_literal_tests;
pub mod intake;
#[cfg(any(test, feature = "test-support"))]
pub mod memory_adapter;
pub mod mrkdwn;
pub mod notice_reply;
pub mod owner_reply;
pub mod owner_turn;
pub mod posts;
pub mod reply;
#[cfg(feature = "hub-slack")]
pub mod report_claims;
pub mod router;
pub mod session;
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
pub mod transcript;
#[cfg(feature = "hub-slack")]
pub mod turn_approval;
pub mod turn_outcome;
#[cfg(feature = "hub-slack")]
pub mod turn_status;
pub mod turns;
pub mod work_tools;
