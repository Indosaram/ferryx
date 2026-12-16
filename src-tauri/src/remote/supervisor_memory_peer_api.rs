//! Owning lane: lane 7 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement
//! `POST /api/v1/supervisor/peer/memory-sync`: one `ferryx_hub::sync::MemoryExchangeRequest`
//! from a machine of the same account, answered with a `MemoryExchangeResponse` through the
//! local `MemoryBackend` on **every** lease role (it never answers `SUPERVISOR_STANDBY`, so a
//! machine that just lost the lease still hands over its newest rows). End-to-end only
//! (`relay_server::E2E_ONLY_ROUTES`).
//!
//! The route, capability `supervisorMemorySyncV1` and `Operation::SupervisorPeerMemorySync` are
//! frozen by Task 1. Until lane 7 lands this answers `NOT_IMPLEMENTED`.
use super::*;

/// `POST /api/v1/supervisor/peer/memory-sync`.
pub(crate) async fn http_peer_memory_sync() -> Response {
    supervisor_api::service_refusal(&ferryx_hub::supervisor_chat::ops::not_implemented(
        "supervisor/peer/memory-sync",
    ))
}
