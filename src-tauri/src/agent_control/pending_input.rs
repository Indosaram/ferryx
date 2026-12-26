//! Re-export of [`ferryx_remote_gateway::agent_control::pending_input`] plus the durable
//! `MachineOperationJournal` integration test suite.

pub use ferryx_remote_gateway::agent_control::pending_input::*;

#[cfg(test)]
#[path = "pending_input_tests.rs"]
mod tests;
