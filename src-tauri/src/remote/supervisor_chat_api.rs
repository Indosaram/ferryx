//! Re-export of [`ferryx_hub_runtime::remote::server::supervisor_chat_api`] plus
//! `DaemonServer`-coupled supervisor chat route tests.

pub use ferryx_hub_runtime::remote::server::supervisor_chat_api::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::supervisor_api::{no_store, service_refusal},
    super::*,
    axum::extract::rejection::JsonRejection,
    ferryx_hub::supervisor::request::RequestFailure,
    ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp, DeferredTurn, PutMemoryInput},
    ferryx_hub::supervisor_chat::{CreateThreadInput, SendTurnInput, ThreadListQuery},
    ferryx_hub::sync::MemoryQuery,
};

#[cfg(test)]
#[path = "supervisor_chat_api_tests.rs"]
mod tests;

