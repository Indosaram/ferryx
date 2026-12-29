//! The scope the chat_events suite resolves through `super::*`.

pub use ferryx_hub_runtime::hub_runtime::chat_events::*;

#[allow(unused_imports)]
use {
    crate::remote::state::RemoteGatewayState,
    ferryx_hub::supervisor_chat::ops::{self, ChatEvent},
    ferryx_hub::supervisor_chat::ChatStreamEvent,
    serde_json::json,
    std::sync::Arc,
    tokio::sync::broadcast::error::RecvError,
};

#[path = "chat_events_tests.rs"]
mod tests;
