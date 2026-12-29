//! The paired-device routes of supervisor chat, for the phone and CarPlay (plan
//! `goat-supervisor-lease-chat-ui` rev 4, lane 6). Each route maps to one `ChatOp` run through
//! `crate::hub_runtime::chat_dispatch::handle` as `ChatCaller::Device` with the calling device's
//! id, so its sends are recorded as coming from that device.
//!
//! The holder serves them. A standby answers `409 SUPERVISOR_STANDBY` with
//! `{holderMachineId, holderLabel}` except for the memory routes, which are local on every role.
//! The turn, stream and outbox routes of an older app are answered on every role without reaching
//! a hub, as that app reads best: a send `410 INVALID_REQUEST` with a `userMessage` saying it was
//! not sent (it gives the text back to its composer), the outbox `404` (no outbox there), a
//! stream or stop `410 CHAT_TURN_RETIRED`. Chat runs in the supervisor's pane sessions
//! (`supervisorPane`).
//!
//! Access follows the existing supervisor routes: a mirror device is refused outright, a
//! view-only device may read, and only a machine Control device agent control admits may send a
//! create a thread, open or write a pane session, or write or forget a memory. No harness write
//! route exists here, by design: a harness row names an arbitrary command.
//!
//! | handler | route | op |
//! | --- | --- | --- |
//! | [`http_list_threads`] | `GET /api/v1/supervisor/chat/threads` | `listThreads` |
//! | [`http_create_thread`] | `POST /api/v1/supervisor/chat/threads` | `createThread` |
//! | [`http_thread_detail`] | `GET /api/v1/supervisor/chat/threads/{id}` | `threadDetail` |
//! | [`http_create_child_thread`] | `POST /api/v1/supervisor/chat/threads/{id}/children` | `createChildThread` |
//! | [`http_thread_events`] | `GET /api/v1/supervisor/chat/threads/{id}/events` | `threadEvents` |
//! | [`http_list_harnesses`] | `GET /api/v1/supervisor/harnesses` | `listHarnesses` |
//! | [`http_discover_harnesses`] | `GET /api/v1/supervisor/harnesses/discover` | `discoverHarnesses` |
//! | [`http_list_mcp_servers`] | `GET /api/v1/supervisor/mcp-servers` | `listMcpServers` |
//! | [`http_runtime_stamps`] | `GET /api/v1/supervisor/runtime-stamps` | `runtimeStamps` |
//! | [`http_query_memories`] | `GET /api/v1/supervisor/memories` | `queryMemories` |
//! | [`http_put_memory`] | `POST /api/v1/supervisor/memories` | `putMemory` |
//! | [`http_forget_memory`] | `DELETE /api/v1/supervisor/memories/{id}` | `forgetMemory` |
//! | [`http_chat_turn_retired`] | the stream and cancel routes | `410 CHAT_TURN_RETIRED` |
//! | [`http_chat_send_retired`] | `POST .../threads/{id}/turns` | `410 INVALID_REQUEST`, not sent |
//! | [`http_chat_outbox_retired`] | `GET .../outbox`, `DELETE .../outbox/{requestId}` | `404 NOT_FOUND` |
use super::*;

use axum::extract::rejection::JsonRejection;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp, PutMemoryInput};
use ferryx_hub::supervisor_chat::{CreateThreadInput, ThreadListQuery};
use ferryx_hub::sync::MemoryQuery;

use super::supervisor_api::{no_store, service_refusal};

/// Runs one device op: `chat_dispatch::handle` in the daemon, a fake in the route tests.
#[async_trait::async_trait]
pub trait DeviceDispatch: Send + Sync {
    async fn run(&self, op: ChatOp) -> Result<serde_json::Value, RequestFailure>;
}

struct DaemonDispatch {
    state: Arc<RemoteGatewayState>,
    device_id: String,
}

#[async_trait::async_trait]
impl DeviceDispatch for DaemonDispatch {
    async fn run(&self, op: ChatOp) -> Result<serde_json::Value, RequestFailure> {
        let caller = ChatCaller::Device(self.device_id.clone());
        crate::hub_runtime::chat_dispatch::handle(&self.state, op, caller).await
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// The route tests' dispatcher for this thread's gateway.
    static TEST_DISPATCH: std::cell::RefCell<Option<Arc<dyn DeviceDispatch>>> =
        const { std::cell::RefCell::new(None) };
}

/// Answers this thread's device routes with `dispatch`, or with `None` with the daemon's
/// dispatcher again (route tests).
#[cfg(any(test, feature = "test-support"))]
pub fn dispatch_for_test(dispatch: Option<Arc<dyn DeviceDispatch>>) {
    TEST_DISPATCH.with(|slot| *slot.borrow_mut() = dispatch);
}

fn dispatcher(state: &Arc<RemoteGatewayState>, device_id: &str) -> Arc<dyn DeviceDispatch> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(seam) = TEST_DISPATCH.with(|slot| slot.borrow().clone()) {
        return seam;
    }
    let dispatch = DaemonDispatch {
        state: state.clone(),
        device_id: device_id.to_owned(),
    };
    Arc::new(dispatch)
}

/// Where a device op is answered.
enum Placement {
    /// Only the lease holder runs it; a standby refuses it naming the holder.
    Holder,
    /// Memory, and an older app's turn and outbox ops (refused as retired): this daemon answers
    /// on every lease role.
    Local,
}

fn placement(op: &ChatOp) -> Placement {
    if op.is_memory() || op.is_retired_chat_turn() {
        Placement::Local
    } else {
        Placement::Holder
    }
}

fn invalid(message: &'static str) -> Response {
    reference_chat_error(ScopeErrorCode::InvalidRequest, message)
}

/// Admits the device (a mutating route needs an admitted machine Control device), checks the
/// requested `supervisorId` against this machine's hosted bot (`SUPERVISOR_NOT_HOSTED` 409),
/// then runs `op`. Device auth is checked before malformed requests or bot mismatches.
async fn respond(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    mutation: bool,
    supervisor_id: Result<Option<String>, ()>,
    op: Result<ChatOp, &'static str>,
) -> Response {
    let device = match agent_control_service::http_device_async(state, headers, mutation).await {
        Ok(device) => device,
        Err(response) => return response,
    };
    let supervisor_id = match supervisor_id {
        Ok(id) => id,
        Err(()) => return invalid("supervisorId must be a string"),
    };
    if let Err(failure) = crate::hub_runtime::require_hosted_bot_async(
        Some(state),
        supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return service_refusal(&failure);
    }
    let op = match op {
        Ok(op) => op,
        Err(message) => return invalid(message),
    };
    let dispatch = dispatcher(state, &device.id);
    match placement(&op) {
        Placement::Holder => {
            if let Some(refusal) = crate::hub_runtime::standby_refusal() {
                return service_refusal(&refusal);
            }
            answer(dispatch.run(op).await)
        }
        Placement::Local => answer(dispatch.run(op).await),
    }
}

fn answer(result: Result<serde_json::Value, RequestFailure>) -> Response {
    match result {
        Ok(value) => no_store(value),
        Err(failure) => service_refusal(&failure),
    }
}

/// `GET /api/v1/supervisor/chat/threads?projectBinding&parentThreadId&topLevelOnly&limit`.
pub async fn http_list_threads(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    query: Result<Query<ThreadListQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    let op = query
        .map(|Query(query)| ChatOp::ListThreads { query })
        .map_err(|_| "the query must be [projectBinding][&parentThreadId][&topLevelOnly][&limit]");
    respond(&state, &headers, false, bot_id, op).await
}

/// `POST /api/v1/supervisor/chat/threads` with a `CreateThreadInput` body.
pub async fn http_create_thread(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let (bot_id, op) =
        parse_bot_and_body::<CreateThreadInput>(bot, body, "the body must be a thread to create");
    respond(
        &state,
        &headers,
        true,
        bot_id,
        op.map(|input| ChatOp::CreateThread { input }),
    )
    .await
}

/// `GET /api/v1/supervisor/chat/threads/{id}`.
pub async fn http_thread_detail(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(thread_id): AxumPath<String>,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(
        &state,
        &headers,
        false,
        bot_id,
        Ok(ChatOp::ThreadDetail { thread_id }),
    )
    .await
}

/// `POST /api/v1/supervisor/chat/threads/{id}/children` with a `CreateThreadInput` body; the
/// path names the parent.
pub async fn http_create_child_thread(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(parent_thread_id): AxumPath<String>,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let (bot_id, op) = parse_bot_and_body::<CreateThreadInput>(
        bot,
        body,
        "the body must be a child thread to create",
    );
    respond(
        &state,
        &headers,
        true,
        bot_id,
        op.map(|input| ChatOp::CreateChildThread {
            parent_thread_id,
            input,
        }),
    )
    .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EventsQuery {
    #[serde(default)]
    since_revision: i64,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/chat/threads/{id}/events?sinceRevision&limit`.
pub async fn http_thread_events(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(thread_id): AxumPath<String>,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> Response {
    let (bot_id, op) = match query {
        Ok(Query(query)) => (
            Ok(query.supervisor_id),
            Ok(ChatOp::ThreadEvents {
                thread_id,
                since_revision: query.since_revision,
                limit: query.limit,
            }),
        ),
        Err(_) => (Ok(None), Err("the query must be [sinceRevision][&limit]")),
    };
    respond(&state, &headers, false, bot_id, op).await
}

/// The stream and stop routes of an older app (`GET .../threads/{id}/stream`,
/// `POST .../threads/{id}/turns/{requestId}/cancel`): `410 CHAT_TURN_RETIRED`.
pub async fn http_chat_turn_retired(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    retired(
        &state,
        &headers,
        ferryx_hub::supervisor_chat::ops::turn_retired(),
    )
    .await
}

/// An older app's send (`POST .../threads/{id}/turns`): `410 INVALID_REQUEST` with a
/// `userMessage` saying it was not sent, so that app gives the text back to its composer.
pub async fn http_chat_send_retired(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    retired(
        &state,
        &headers,
        ferryx_hub::supervisor_chat::ops::turn_not_sent(),
    )
    .await
}

/// An older app's outbox routes (`GET /api/v1/supervisor/chat/outbox`,
/// `DELETE /api/v1/supervisor/chat/outbox/{requestId}`): `404`, read there as no outbox.
pub async fn http_chat_outbox_retired(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Response {
    retired(
        &state,
        &headers,
        ferryx_hub::supervisor_chat::ops::no_outbox(),
    )
    .await
}

/// The device is admitted as for a read, then given `answer` without the request being read or a
/// hub reached.
async fn retired(
    state: &Arc<RemoteGatewayState>,
    headers: &HeaderMap,
    answer: RequestFailure,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(state, headers, false).await {
        return response;
    }
    service_refusal(&answer)
}

/// `POST /api/v1/supervisor/chat/threads/{id}/continue`: opens an ordinary agent pane on the
/// holder that continues the History thread.
pub async fn http_continue_thread(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(thread_id): AxumPath<String>,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(
        &state,
        &headers,
        true,
        bot_id,
        Ok(ChatOp::ContinueThread { thread_id }),
    )
    .await
}

/// `GET /api/v1/supervisor/harnesses`: the holder's harness list (env var names and
/// `configured` only, never a secret).
pub async fn http_list_harnesses(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(
        &state,
        &headers,
        false,
        bot_id,
        Ok(ChatOp::ListHarnesses {}),
    )
    .await
}

/// `GET /api/v1/supervisor/harnesses/discover`: the harness CLIs found on the holder.
pub async fn http_discover_harnesses(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(
        &state,
        &headers,
        false,
        bot_id,
        Ok(ChatOp::DiscoverHarnesses {}),
    )
    .await
}

/// `GET /api/v1/supervisor/mcp-servers`: the holder's configured external MCP servers
/// (env var names and `configured` only, never a secret; no write route exists on the device API).
pub async fn http_list_mcp_servers(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(
        &state,
        &headers,
        false,
        bot_id,
        Ok(ChatOp::ListMcpServers {}),
    )
    .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RuntimeStampsQuery {
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/runtime-stamps?threadId&limit`.
pub async fn http_runtime_stamps(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    query: Result<Query<RuntimeStampsQuery>, QueryRejection>,
) -> Response {
    let (bot_id, op) = match query {
        Ok(Query(query)) => (
            Ok(query.supervisor_id),
            Ok(ChatOp::RuntimeStamps {
                thread_id: query.thread_id,
                limit: query.limit,
            }),
        ),
        Err(_) => (Ok(None), Err("the query must be [threadId][&limit]")),
    };
    respond(&state, &headers, false, bot_id, op).await
}

/// `GET /api/v1/supervisor/memories?scope&projectBinding&threadId&q&sinceRevision&includeDeleted&limit`.
pub async fn http_query_memories(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    query: Result<Query<MemoryQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    let op = query
        .map(|Query(query)| ChatOp::QueryMemories { query })
        .map_err(|_| "the query must be a memory filter");
    respond(&state, &headers, false, bot_id, op).await
}

/// `POST /api/v1/supervisor/memories` with a `PutMemoryInput` body.
pub async fn http_put_memory(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let (bot_id, op) =
        parse_bot_and_body::<PutMemoryInput>(bot, body, "the body must be {scope, content, ...}");
    respond(
        &state,
        &headers,
        true,
        bot_id,
        op.map(|input| ChatOp::PutMemory { input }),
    )
    .await
}

/// `DELETE /api/v1/supervisor/memories/{id}`.
pub async fn http_forget_memory(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(memory_id): AxumPath<String>,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(
        &state,
        &headers,
        true,
        bot_id,
        Ok(ChatOp::ForgetMemory { memory_id }),
    )
    .await
}

/// `POST /api/v1/supervisor/chat/pane`: one pane-session op (`supervisor*`), for a paired device.
pub async fn http_supervisor_pane(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    let op = body
        .ok()
        .and_then(|Json(value)| serde_json::from_value::<ChatOp>(value).ok())
        .filter(ChatOp::is_supervisor_pane)
        .ok_or("the body must be a supervisor session op");
    let writes = op.as_ref().is_ok_and(ChatOp::mutates);
    respond(&state, &headers, writes, bot_id, op).await
}

fn parse_bot_and_body<T: serde::de::DeserializeOwned>(
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
    err_msg: &'static str,
) -> (Result<Option<String>, ()>, Result<T, &'static str>) {
    let query_bot = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    let mut value = match body {
        Ok(Json(v)) => v,
        Err(_) => return (query_bot, Err(err_msg)),
    };
    let body_bot = super::supervisor_api::extract_supervisor_id_opt(&mut value);
    let combined = match (query_bot, body_bot) {
        (Ok(Some(q)), Ok(Some(b))) if q != b => Err(()),
        (Ok(q), Ok(b)) => Ok(q.or(b)),
        _ => Err(()),
    };
    let parsed = serde_json::from_value::<T>(value).map_err(|_| err_msg);
    (combined, parsed)
}
