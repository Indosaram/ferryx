//! Re-export of [`ferryx_hub_runtime::hub_runtime::chat_events`] plus `DaemonServer`-coupled
//! chat event tests.

pub use ferryx_hub_runtime::hub_runtime::chat_events::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    crate::remote::state::RemoteGatewayState,
    ferryx_hub::supervisor_chat::ops::{self, ActivityState, ChatEvent},
    ferryx_hub::supervisor_chat::ChatStreamEvent,
    serde_json::json,
    std::collections::{HashMap, VecDeque},
    std::sync::Arc,
    tokio::sync::broadcast::error::RecvError,
};

#[cfg(test)]
#[path = "chat_events_tests.rs"]
mod tests;
