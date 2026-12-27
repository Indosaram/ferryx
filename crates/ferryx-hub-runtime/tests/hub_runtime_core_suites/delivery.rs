//! The scope the gateway delivery suite resolves through `super::*`.

pub use ferryx_hub_runtime::agent_control_fence::supervisor_fence;
pub use ferryx_remote_gateway::agent_control::delivery::*;

#[path = "delivery_tests.rs"]
mod tests;
