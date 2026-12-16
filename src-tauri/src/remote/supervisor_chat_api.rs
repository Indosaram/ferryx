//! Owning lane: lane 6 (plan `goat-supervisor-lease-chat-ui` rev 4). Implement the paired
//! device routes of supervisor chat for the phone and CarPlay. Each maps to one `ChatOp` run
//! through `crate::hub_runtime::chat_dispatch::handle` as `ChatCaller::Device`. The holder serves
//! them; a standby answers `409 SUPERVISOR_STANDBY` with `{holderMachineId, holderLabel}` except
//! `POST .../turns` (forward or queue, may answer `202 {status: "queued"}`), the outbox routes
//! and the memory routes (local on every role). `POST .../turns` requires `requestId`. Scope
//! and permission follow the existing supervisor routes (a view-only device cannot send, write
//! memory or discard). No harness write route exists here, by design.
//!
//! Route table (registered in `remote/server.rs`, `api_catalog.rs` and
//! `relay_server::allowed_http_route`, all frozen by Task 1):
//!
//! | handler | route | op |
//! | --- | --- | --- |
//! | [`http_list_threads`] | `GET /api/v1/supervisor/chat/threads` | `listThreads` |
//! | [`http_create_thread`] | `POST /api/v1/supervisor/chat/threads` | `createThread` |
//! | [`http_thread_detail`] | `GET /api/v1/supervisor/chat/threads/{id}` | `threadDetail` |
//! | [`http_create_child_thread`] | `POST /api/v1/supervisor/chat/threads/{id}/children` | `createChildThread` |
//! | [`http_thread_events`] | `GET /api/v1/supervisor/chat/threads/{id}/events` | `threadEvents` |
//! | [`http_send_turn`] | `POST /api/v1/supervisor/chat/threads/{id}/turns` | `sendTurn` |
//! | [`http_list_harnesses`] | `GET /api/v1/supervisor/harnesses` | `listHarnesses` |
//! | [`http_discover_harnesses`] | `GET /api/v1/supervisor/harnesses/discover` | `discoverHarnesses` |
//! | [`http_runtime_stamps`] | `GET /api/v1/supervisor/runtime-stamps` | `runtimeStamps` |
//! | [`http_query_memories`] | `GET /api/v1/supervisor/memories` | `queryMemories` |
//! | [`http_put_memory`] | `POST /api/v1/supervisor/memories` | `putMemory` |
//! | [`http_forget_memory`] | `DELETE /api/v1/supervisor/memories/{id}` | `forgetMemory` |
//! | [`http_outbox_list`] | `GET /api/v1/supervisor/chat/outbox` | `outboxList` |
//! | [`http_outbox_discard`] | `DELETE /api/v1/supervisor/chat/outbox/{requestId}` | `outboxDiscard` |
//!
//! Handler names are frozen; their extractors are lane 6's. Until lane 6 lands every route
//! answers `NOT_IMPLEMENTED`.
use super::*;

fn not_implemented(route: &str) -> Response {
    supervisor_api::service_refusal(&ferryx_hub::supervisor_chat::ops::not_implemented(route))
}

/// `GET /api/v1/supervisor/chat/threads`.
pub(crate) async fn http_list_threads() -> Response {
    not_implemented("GET /api/v1/supervisor/chat/threads")
}

/// `POST /api/v1/supervisor/chat/threads`.
pub(crate) async fn http_create_thread() -> Response {
    not_implemented("POST /api/v1/supervisor/chat/threads")
}

/// `GET /api/v1/supervisor/chat/threads/{id}`.
pub(crate) async fn http_thread_detail() -> Response {
    not_implemented("GET /api/v1/supervisor/chat/threads/{id}")
}

/// `POST /api/v1/supervisor/chat/threads/{id}/children`.
pub(crate) async fn http_create_child_thread() -> Response {
    not_implemented("POST /api/v1/supervisor/chat/threads/{id}/children")
}

/// `GET /api/v1/supervisor/chat/threads/{id}/events`.
pub(crate) async fn http_thread_events() -> Response {
    not_implemented("GET /api/v1/supervisor/chat/threads/{id}/events")
}

/// `POST /api/v1/supervisor/chat/threads/{id}/turns`.
pub(crate) async fn http_send_turn() -> Response {
    not_implemented("POST /api/v1/supervisor/chat/threads/{id}/turns")
}

/// `GET /api/v1/supervisor/harnesses`.
pub(crate) async fn http_list_harnesses() -> Response {
    not_implemented("GET /api/v1/supervisor/harnesses")
}

/// `GET /api/v1/supervisor/harnesses/discover`.
pub(crate) async fn http_discover_harnesses() -> Response {
    not_implemented("GET /api/v1/supervisor/harnesses/discover")
}

/// `GET /api/v1/supervisor/runtime-stamps`.
pub(crate) async fn http_runtime_stamps() -> Response {
    not_implemented("GET /api/v1/supervisor/runtime-stamps")
}

/// `GET /api/v1/supervisor/memories`.
pub(crate) async fn http_query_memories() -> Response {
    not_implemented("GET /api/v1/supervisor/memories")
}

/// `POST /api/v1/supervisor/memories`.
pub(crate) async fn http_put_memory() -> Response {
    not_implemented("POST /api/v1/supervisor/memories")
}

/// `DELETE /api/v1/supervisor/memories/{id}`.
pub(crate) async fn http_forget_memory() -> Response {
    not_implemented("DELETE /api/v1/supervisor/memories/{id}")
}

/// `GET /api/v1/supervisor/chat/outbox`.
pub(crate) async fn http_outbox_list() -> Response {
    not_implemented("GET /api/v1/supervisor/chat/outbox")
}

/// `DELETE /api/v1/supervisor/chat/outbox/{requestId}`.
pub(crate) async fn http_outbox_discard() -> Response {
    not_implemented("DELETE /api/v1/supervisor/chat/outbox/{requestId}")
}
