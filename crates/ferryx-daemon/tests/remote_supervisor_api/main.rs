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
    pub mod server {
        pub use crate::remote_support::server::*;

        #[path = "."]
        pub mod supervisor_api {
            pub use ferryx_daemon::remote::server::supervisor_api::*;

            use {
                super::*,
                crate::hub_runtime::{HubStartError, LanePauseError},
            };

            #[path = "supervisor_api_tests.rs"]
            mod tests;
        }

        #[path = "."]
        pub mod supervisor_chat_api {
            pub use ferryx_daemon::remote::server::supervisor_chat_api::*;

            use {
                super::supervisor_api::{no_store, service_refusal},
                super::*,
                axum::extract::rejection::JsonRejection,
                ferryx_hub::supervisor::request::RequestFailure,
                ferryx_hub::supervisor_chat::ops::{
                    ChatCaller, ChatOp, DeferredTurn, PutMemoryInput,
                },
                ferryx_hub::supervisor_chat::{CreateThreadInput, SendTurnInput, ThreadListQuery},
                ferryx_hub::sync::MemoryQuery,
            };

            mod stream_and_mcp_tests;
            #[path = "supervisor_chat_api_tests.rs"]
            mod tests;
        }

        #[path = "."]
        pub mod supervisor_chat_peer_api {
            pub use ferryx_daemon::remote::server::supervisor_chat_peer_api::*;

            use {
                super::*,
                crate::hub_runtime::chat_dispatch::GenerationChatBackend,
                crate::hub_runtime::chat_seams::ChatBackend,
                ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp},
            };

            #[path = "supervisor_chat_peer_api_tests.rs"]
            mod tests;
        }

        #[path = "."]
        pub mod supervisor_memory_peer_api {
            pub use ferryx_daemon::remote::server::supervisor_memory_peer_api::*;

            use {
                super::*,
                crate::hub_runtime::chat_seams::MemoryBackend,
                crate::hub_runtime::memory_sync::{emit_memory_changed, StoreMemoryBackend},
                ferryx_hub::supervisor::request::RequestFailure,
                ferryx_hub::sync::MemoryExchangeRequest,
            };

            #[path = "supervisor_memory_peer_api_tests.rs"]
            mod tests;
        }
    }
}
