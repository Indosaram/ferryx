//! Owning lane: lane 5 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement
//! `POST /api/v1/supervisor/peer/chat` on the lease holder: one `ChatOp` from a standby of the
//! same account (the same-account machine rule of `supervisor/peer/converse`), run here as
//! `ChatCaller::PeerMachine(machineId)` and never forwarded; a standby answers
//! `SUPERVISOR_STANDBY`. End-to-end transport is enforced by the standby's client (`e2e_only`)
//! and `relay_server::E2E_ONLY_ROUTES`. A `sendTurn` runs up to 600 s.
//!
//! The route (`remote/server.rs`), capability `supervisorChatPeerV1` and paired operation
//! `Operation::SupervisorPeerChat` are frozen by Task 1. Until lane 5 lands this answers
//! `NOT_IMPLEMENTED`.
use super::*;

/// `POST /api/v1/supervisor/peer/chat`.
pub(crate) async fn http_peer_chat() -> Response {
    supervisor_api::service_refusal(&ferryx_hub::supervisor_chat::ops::not_implemented(
        "supervisor/peer/chat",
    ))
}
