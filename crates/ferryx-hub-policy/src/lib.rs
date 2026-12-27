//! Hub policy: what may be sent, spent, judged and reported, and the durable rules behind it.
//! Every module of `ferryx-hub-core` is reachable here under the same path.
#![deny(clippy::print_stdout)]

pub use ferryx_hub_core::*;

pub mod autonomy;
pub mod chat;
pub mod commitments;
pub mod cron;
pub mod cron_payload;
pub mod cron_presets;
pub mod inbox_mail;
pub mod inbox_prefilter;
pub mod inbox_sources;
pub mod irreversible;
pub mod judge;
pub mod ledger;
pub mod mail_brief;
pub mod outages;
pub mod outbound_rate;
pub mod owner_alert;
pub mod owner_directives;
pub mod ports;
pub mod report_adoption;
pub mod report_feedback;
pub mod report_gate;
pub mod report_mutation;
pub mod report_rules;
pub mod security;
pub mod spend_guard;
pub mod supervisor;
pub mod tool_output;
pub mod usage;
