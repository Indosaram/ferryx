//! The paired-device routes of supervisor chat, for the phone and CarPlay (plan
//! `goat-supervisor-lease-chat-ui` rev 4, lane 6). Each route maps to one `ChatOp` run through
//! `crate::hub_runtime::chat_dispatch::handle` as `ChatCaller::Device` with the calling device's
//! id, so its sends are recorded as coming from that device.
//!
//! The holder serves them. A standby answers `409 SUPERVISOR_STANDBY` with
//! `{holderMachineId, holderLabel}` except for `POST .../turns` (the dispatcher forwards it to
//! the holder or queues it, answered `202 {status: "queued"}`), the outbox routes and the memory
//! routes, which are local on every role. `POST .../turns` requires `requestId`: the holder runs
//! one `requestId` at most once, so a phone that lost an answer resends the same id.
//!
//! Access follows the existing supervisor routes: a mirror device is refused outright, a
//! view-only device may read, and only a machine Control device agent control admits may send a
//! turn, create a thread, write or forget a memory or discard an outbox entry. No harness write
//! route exists here, by design: a harness row names an arbitrary command.
//!
//! A turn may run for up to 600 s, but the relay gives a forwarded `POST .../turns` only
//! `REFERENCE_SUBMIT_DEADLINE_MS + 15 s`. The route waits [`TURN_WAIT`] (inside that budget) and
//! then answers `202 {status: "running", requestId}`; the turn keeps running and the client
//! follows the `supervisorChat` frame or polls `events`.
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
use super::*;

use axum::extract::rejection::JsonRejection;
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp, DeferredTurn, PutMemoryInput};
use ferryx_hub::supervisor_chat::{CreateThreadInput, SendTurnInput, ThreadListQuery};
use ferryx_hub::sync::MemoryQuery;

use super::supervisor_api::{no_store, service_refusal};

/// How long `POST .../turns` waits for the turn before answering `202 {status: "running"}`.
/// The relay cuts a forwarded turn at `REFERENCE_SUBMIT_DEADLINE_MS + 15 s`; waiting 5 s less
/// than the deadline leaves 20 s for admission and the answer.
pub(crate) const TURN_WAIT: Duration = Duration::from_millis(
    crate::remote::reference_chat::input::REFERENCE_SUBMIT_DEADLINE_MS - 5_000,
);

/// Runs one device op: `chat_dispatch::handle` in the daemon, a fake in the route tests.
#[async_trait::async_trait]
pub(crate) trait DeviceDispatch: Send + Sync {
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

#[cfg(test)]
thread_local! {
    /// The route tests' dispatcher and turn wait for this thread's gateway.
    static TEST_DISPATCH: std::cell::RefCell<Option<(Arc<dyn DeviceDispatch>, Duration)>> =
        const { std::cell::RefCell::new(None) };
}

/// Answers this thread's device routes with `dispatch` and `turn_wait`, or with `None` with the
/// daemon's dispatcher again (route tests).
#[cfg(test)]
pub(crate) fn dispatch_for_test(dispatch: Option<(Arc<dyn DeviceDispatch>, Duration)>) {
    TEST_DISPATCH.with(|slot| *slot.borrow_mut() = dispatch);
}

fn dispatcher(
    state: &Arc<RemoteGatewayState>,
    device_id: &str,
) -> (Arc<dyn DeviceDispatch>, Duration) {
    #[cfg(test)]
    if let Some(seam) = TEST_DISPATCH.with(|slot| slot.borrow().clone()) {
        return seam;
    }
    let dispatch = DaemonDispatch {
        state: state.clone(),
        device_id: device_id.to_owned(),
    };
    (Arc::new(dispatch), TURN_WAIT)
}

/// Where a device op is answered.
enum Placement {
    /// Only the lease holder runs it; a standby refuses it naming the holder.
    Holder,
    /// A send: run on the holder, forwarded or queued by a standby.
    Turn,
    /// Memory and outbox: this daemon answers on every lease role.
    Local,
}

fn placement(op: &ChatOp) -> Placement {
    if op.is_memory() || op.is_outbox() {
        Placement::Local
    } else if matches!(op, ChatOp::SendTurn { .. }) {
        Placement::Turn
    } else {
        Placement::Holder
    }
}

fn invalid(message: &'static str) -> Response {
    reference_chat_error(ScopeErrorCode::InvalidRequest, message)
}

fn accepted(value: serde_json::Value) -> Response {
    (
        StatusCode::ACCEPTED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(value),
    )
        .into_response()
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
    let (dispatch, turn_wait) = dispatcher(state, &device.id);
    match placement(&op) {
        Placement::Holder => {
            if let Some(refusal) = crate::hub_runtime::standby_refusal() {
                return service_refusal(&refusal);
            }
            answer(dispatch.run(op).await)
        }
        Placement::Local => answer(dispatch.run(op).await),
        Placement::Turn => send_turn(dispatch, op, turn_wait).await,
    }
}

fn answer(result: Result<serde_json::Value, RequestFailure>) -> Response {
    match result {
        Ok(value) => no_store(value),
        Err(failure) => service_refusal(&failure),
    }
}

/// Runs a send in its own task so it outlives the request: past `turn_wait` the device gets
/// `202 {status: "running", requestId}` and the turn finishes on the holder regardless. A send
/// the dispatcher deferred (queued on a standby, still running on the holder) is also 202.
async fn send_turn(dispatch: Arc<dyn DeviceDispatch>, op: ChatOp, turn_wait: Duration) -> Response {
    let request_id = op.request_id().unwrap_or_default().to_owned();
    let admitted = crate::hub_runtime::admitted_bot();
    let mut turn = tokio::spawn(async move {
        let (result, refusal) = crate::hub_runtime::with_admitted(admitted, dispatch.run(op)).await;
        // A send that failed because its bot was switched away says so.
        result.map_err(|failure| refusal.unwrap_or(failure))
    });
    match tokio::time::timeout(turn_wait, &mut turn).await {
        Err(_) => accepted(
            serde_json::to_value(DeferredTurn::Running { request_id })
                .expect("a deferred turn serializes"),
        ),
        Ok(Err(join)) => service_refusal(&RequestFailure::new(
            "INTERNAL",
            format!("the send stopped before it answered: {join}"),
        )),
        Ok(Ok(Err(failure))) => service_refusal(&failure),
        Ok(Ok(Ok(value))) => {
            if serde_json::from_value::<DeferredTurn>(value.clone()).is_ok() {
                accepted(value)
            } else {
                no_store(value)
            }
        }
    }
}

/// `GET /api/v1/supervisor/chat/threads?projectBinding&parentThreadId&topLevelOnly&limit`.
pub(crate) async fn http_list_threads(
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
pub(crate) async fn http_create_thread(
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
pub(crate) async fn http_thread_detail(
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
pub(crate) async fn http_create_child_thread(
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
pub(crate) struct EventsQuery {
    #[serde(default)]
    since_revision: i64,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/chat/threads/{id}/events?sinceRevision&limit`.
pub(crate) async fn http_thread_events(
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

/// `POST /api/v1/supervisor/chat/threads/{id}/turns` with a `SendTurnInput` body naming its
/// `requestId`.
pub(crate) async fn http_send_turn(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(thread_id): AxumPath<String>,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let (bot_id, parsed) =
        parse_bot_and_body::<SendTurnInput>(bot, body, "the body must be {prompt, requestId, ...}");
    let op = match parsed {
        Ok(input)
            if input
                .request_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty()) =>
        {
            Ok(ChatOp::SendTurn { thread_id, input })
        }
        Ok(_) => Err("a send needs its requestId"),
        Err(message) => Err(message),
    };
    respond(&state, &headers, true, bot_id, op).await
}

/// `POST /api/v1/supervisor/chat/threads/{id}/turns/{requestId}/cancel`: idempotently requests
/// cancellation of an in-flight turn.
pub(crate) async fn http_cancel_turn(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath((thread_id, request_id)): AxumPath<(String, String)>,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    let op = if thread_id.trim().is_empty() {
        Err("a cancel needs its threadId")
    } else if request_id.trim().is_empty() {
        Err("a cancel needs its requestId")
    } else {
        Ok(ChatOp::CancelTurn {
            thread_id,
            request_id,
        })
    };
    respond(&state, &headers, true, bot_id, op).await
}

/// `GET /api/v1/supervisor/harnesses`: the holder's harness list (env var names and
/// `configured` only, never a secret).
pub(crate) async fn http_list_harnesses(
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
pub(crate) async fn http_discover_harnesses(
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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct RuntimeStampsQuery {
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/runtime-stamps?threadId&limit`.
pub(crate) async fn http_runtime_stamps(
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
pub(crate) async fn http_query_memories(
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
pub(crate) async fn http_put_memory(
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
pub(crate) async fn http_forget_memory(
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

/// `GET /api/v1/supervisor/chat/outbox`: this daemon's queued and failed sends.
pub(crate) async fn http_outbox_list(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
) -> Response {
    let bot_id = match bot {
        Ok(Query(q)) => Ok(q.supervisor_id),
        Err(_) => Err(()),
    };
    respond(&state, &headers, false, bot_id, Ok(ChatOp::OutboxList {})).await
}

/// `DELETE /api/v1/supervisor/chat/outbox/{requestId}`.
pub(crate) async fn http_outbox_discard(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(request_id): AxumPath<String>,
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
        Ok(ChatOp::OutboxDiscard { request_id }),
    )
    .await
}

/// Maps a structured attachment staging error to its HTTP status and JSON error envelope.
pub(crate) fn attachment_error_response(
    error: &crate::hub_runtime::chat_attachments::AttachmentStageError,
) -> Response {
    let status = StatusCode::from_u16(error.http_status())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "error": {
                "code": error.code(),
                "message": error.message(),
            }
        })),
    )
        .into_response()
}

/// `POST /api/v1/supervisor/chat/attachments`: stages one attachment outside `hub.sqlite`
/// and returns its verified `AttachmentRef` receipt (`sha256`, `sizeBytes`).
pub(crate) async fn http_stage_attachment(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    bot: Result<Query<super::supervisor_api::SupervisorBotQuery>, QueryRejection>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if let Err(response) = agent_control_service::http_device_async(&state, &headers, true).await {
        return response;
    }
    let (bot_id, parsed) = parse_bot_and_body::<
        crate::hub_runtime::chat_attachments::StageAttachmentRequest,
    >(
        bot,
        body,
        "the body must be {name, mediaType, data, ...}",
    );
    let supervisor_id = match bot_id {
        Ok(id) => id,
        Err(()) => return invalid("supervisorId must be a string"),
    };
    if let Err(failure) = crate::hub_runtime::require_hosted_bot_async(
        Some(&state),
        supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .await
    {
        return service_refusal(&failure);
    }
    if let Some(refusal) = crate::hub_runtime::standby_refusal() {
        return service_refusal(&refusal);
    }
    let request = match parsed {
        Ok(request) => request,
        Err(message) => return invalid(message),
    };
    match crate::hub_runtime::chat_attachments::stage_attachment(request).await {
        Ok(receipt) => match serde_json::to_value(receipt) {
            Ok(value) => no_store(value),
            Err(error) => crate::remote::server::machine_error_with_details(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
                &format!("failed to serialize attachment receipt: {error}"),
                serde_json::Map::new(),
            ),
        },
        Err(error) => attachment_error_response(&error),
    }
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

#[cfg(test)]
#[path = "supervisor_chat_api_tests.rs"]
mod tests;
