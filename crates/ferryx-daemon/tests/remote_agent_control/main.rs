#![allow(unused_imports, dead_code)]

#[path = "../remote_support/mod.rs"]
mod remote_support;

pub use remote_support::*;

/// Mirrors the `remote` module tree these tests were inline in, so `super::` paths and the
/// re-exec test filters resolve unchanged.
#[path = "."]
mod remote {
    pub use crate::remote_support::remote::*;

    #[path = "."]
    pub mod reference_chat {
        pub use ferryx_daemon::remote::reference_chat::*;

        mod route_tests;

        #[path = "."]
        pub mod prompts {
            pub use ferryx_daemon::remote::reference_chat::prompts::*;

            use {
                super::types::ReferencePrompt,
                crate::remote::state::RemoteGatewayState,
                crate::scoped_contracts::ScopeError,
                std::sync::{Arc, Mutex},
            };

            #[path = "prompts_restart_tests.rs"]
            mod restart_tests;
        }
    }

    #[path = "."]
    pub mod server {
        pub use crate::remote_support::server::*;

        #[path = "."]
        pub mod agent_control_service {
            pub use ferryx_remote_gateway::remote::server::agent_control_service::*;

            use ferryx_remote_gateway::remote::server::agent_control_service::list_sessions;

            use {
                super::*,
                crate::agent_control::events::{self, WaitHit},
                crate::agent_control::policy::{self, authorize_agent_control, AuditRecord},
                crate::agent_control::{
                    derive_status, AgentControlOp, AgentControlState, AgentStateSource, AgentTier,
                    ProviderReport,
                },
                crate::scoped_contracts::{Epoch, ScopeError, ScopeErrorCode, TargetRef},
                futures_util::stream::{self, StreamExt as _},
            };

            #[path = "agent_control_service_tests.rs"]
            mod tests;
        }
    }
}
