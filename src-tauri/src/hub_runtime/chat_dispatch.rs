//! Re-export of [`ferryx_hub_runtime::hub_runtime::chat_dispatch`] plus `DaemonServer`-coupled
//! chat dispatch tests.

pub use ferryx_hub_runtime::hub_runtime::chat_dispatch::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::chat_outbox::{self, Outbox},
    super::chat_seams::{ChatBackend, HolderChannel, LinkHolderChannel, MemoryBackend},
    super::holder_forward::HolderCall,
    super::memory_sync::StoreMemoryBackend,
    crate::remote::state::RemoteGatewayState,
    async_trait::async_trait,
    ferryx_hub::supervisor::request::RequestFailure,
    ferryx_hub::supervisor_chat::ops::{self, ChatCaller, ChatEvent, ChatOp},
    ferryx_hub::sync::MemoryStore,
    serde_json::Value,
    std::sync::Arc,
};

#[cfg(test)]
#[path = "chat_dispatch_tests.rs"]
mod tests;
