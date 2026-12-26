//! Re-export of [`ferryx_hub_runtime::remote::server::supervisor_memory_peer_api`] plus
//! `DaemonServer`/`ferryx_account`-coupled peer memory-sync route tests.

pub use ferryx_hub_runtime::remote::server::supervisor_memory_peer_api::*;

#[cfg(test)]
#[allow(unused_imports)]
use {
    super::*,
    crate::hub_runtime::chat_seams::MemoryBackend,
    crate::hub_runtime::memory_sync::{emit_memory_changed, StoreMemoryBackend},
    ferryx_hub::supervisor::request::RequestFailure,
    ferryx_hub::sync::MemoryExchangeRequest,
};

#[cfg(test)]
#[path = "supervisor_memory_peer_api_tests.rs"]
mod tests;
