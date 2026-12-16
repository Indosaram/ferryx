//! Owning lane: lane 7 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement:
//! - [`open_daemon_store`]: the per-machine memory store in the daemon data dir next to the chat
//!   outbox, owner-only, opened through `crate::ipc::run_blocking` on every lease role, kept for
//!   [`current_store`].
//! - [`on_generation_open`]: `ferryx_hub::sync::import_from_hub`, then hand that store to the
//!   generation. Until lane 7 lands it returns the transitional
//!   `MemoryStore::from_hub_pool` (PR #66 behaviour, memories in `hub.sqlite`).
//! - [`StoreMemoryBackend`]: the real `MemoryBackend` over the store.
//! - [`spawn_driver`]: the standby's exchange driver with the holder through `HolderChannel`
//!   (`HolderCall::MemorySync`): a local write (debounced 1 s), holder link up, a role or holder
//!   change and a 60 s tick; backoff 1 s doubling to 30 s; a holder without
//!   `supervisorMemorySyncV1` skipped and reported once. A round that applied rows emits
//!   `ChatEvent::MemoryChanged`.
//!
//! Signatures are frozen by Task 1 (`hub_runtime::spawn_chat_runtime`, `generation.rs`, lane 5
//! and lane 6 call them); stub bodies answer `NOT_IMPLEMENTED`.
use std::sync::Arc;

use async_trait::async_trait;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{not_implemented, ChatOp};
use ferryx_hub::sync::{MemoryExchangeRequest, MemoryExchangeResponse, MemoryStore};
use serde_json::Value;

use super::chat_seams::MemoryBackend;
use crate::remote::state::RemoteGatewayState;

/// Opens this machine's memory store (any role) and keeps it for [`current_store`].
pub(crate) async fn open_daemon_store() -> Result<MemoryStore, RequestFailure> {
    Err(not_implemented("the per-machine supervisor memory store"))
}

/// The store [`open_daemon_store`] opened, if it did.
pub(crate) fn current_store() -> Option<MemoryStore> {
    None
}

/// The memory store a new hub generation serves its memory and chat routes from.
pub(crate) async fn on_generation_open(hub_pool: &ferryx_hub::goals::SqlitePool) -> MemoryStore {
    MemoryStore::from_hub_pool(hub_pool.clone())
}

/// Starts the memory exchange driver for the daemon's lifetime.
pub(crate) fn spawn_driver(state: Arc<RemoteGatewayState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = state;
    })
}

/// [`MemoryBackend`] over [`current_store`].
pub(crate) struct StoreMemoryBackend;

#[async_trait]
impl MemoryBackend for StoreMemoryBackend {
    async fn run(&self, op: ChatOp) -> Result<Value, RequestFailure> {
        Err(not_implemented(&format!("supervisor memory {}", op.name())))
    }

    async fn apply_exchange(
        &self,
        request: MemoryExchangeRequest,
    ) -> Result<MemoryExchangeResponse, RequestFailure> {
        let _ = request;
        Err(not_implemented("supervisor memory exchange"))
    }
}
