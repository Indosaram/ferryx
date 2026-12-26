pub use ferryx_remote_gateway::remote::reference_chat::prompts::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::types::ReferencePrompt,
    crate::remote::state::RemoteGatewayState,
    crate::scoped_contracts::ScopeError,
    std::sync::{Arc, Mutex},
};

#[cfg(test)]
#[path = "prompts_restart_tests.rs"]
mod restart_tests;
