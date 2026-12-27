//! The hub supervisor: it admits work, dispatches and verifies it, and answers the owner. Every
//! module of the lower crates is reachable here under the same path.
#![deny(clippy::print_stdout)]

pub use ferryx_hub_lanes::*;

pub mod chat;
pub mod ports;
pub mod secretary;
pub mod supervisor;
