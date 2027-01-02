//! Schedules, cron remediation, inbox triage and the owner control socket. Every module of the
//! lower crates is reachable here under the same path; `ferryx-hub-chat` is a sibling.
#![deny(clippy::print_stdout)]

pub use ferryx_hub_supervisor::*;

pub mod control;
pub mod cron_exec;
pub mod cron_pin;
pub mod cron_remediate;
pub mod inbox;
pub mod inbox_cards;
pub mod inbox_watch;
pub mod schedule;
pub mod trackers;
