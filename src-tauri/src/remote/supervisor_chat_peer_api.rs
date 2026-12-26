//! Re-export of [`ferryx_hub_runtime::remote::server::supervisor_chat_peer_api`] plus
//! `DaemonServer`/`ferryx_account`-coupled peer chat route tests.

pub use ferryx_hub_runtime::remote::server::supervisor_chat_peer_api::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::*,
    crate::hub_runtime::chat_dispatch::GenerationChatBackend,
    crate::hub_runtime::chat_seams::ChatBackend,
    ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp},
};

#[cfg(test)]
#[path = "supervisor_chat_peer_api_tests.rs"]
mod tests;
