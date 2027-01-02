//! The hub engine: the composition of the hub crates. It re-exports every engine module under one
//! path and gives each lower crate the implementation of the ports it declares.
#![deny(clippy::print_stdout)]

mod wiring;

pub use ferryx_hub_chat::*;
pub use ferryx_hub_ops::{
    control, cron_exec, cron_pin, cron_remediate, inbox, inbox_cards, inbox_watch, schedule,
    trackers,
};
pub use wiring::install;
