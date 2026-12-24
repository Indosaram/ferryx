//! Machine DTOs only. Admission and persistence are owned by later packets.
pub use ferryx_daemon_client::remote::machine_protocol::*;

#[cfg(test)]
#[path = "machine_protocol_tm_tests.rs"]
mod tm_golden_tests;
