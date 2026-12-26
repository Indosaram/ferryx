//! Re-export of [`ferryx_agent_control::pending_input`] plus the daemon's concrete [`Journal`]
//! alias and durable `MachineOperationJournal` integration test suite.

pub use ferryx_agent_control::pending_input::*;

/// The daemon journal this module writes to, when the process has one.
pub type Journal = crate::remote::machine_operation_journal::MachineOperationJournal;

#[cfg(test)]
#[path = "pending_input_tests.rs"]
mod tests;
