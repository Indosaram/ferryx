//! Re-export of [`ferryx_remote_gateway::agent_control::delivery`] plus the `hub`-gated
//! [`supervisor_fence`] re-export and durable gateway delivery test suite.

#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::agent_control_fence::supervisor_fence;
pub use ferryx_remote_gateway::agent_control::delivery::*;

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
