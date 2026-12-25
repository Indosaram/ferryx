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
//! | [`http_resume_stream`] | `GET /api/v1/supervisor/chat/threads/{id}/stream` | `resumeStream` |
//! | [`http_send_turn`] | `POST /api/v1/supervisor/chat/threads/{id}/turns` | `sendTurn` |
//! | [`http_list_harnesses`] | `GET /api/v1/supervisor/harnesses` | `listHarnesses` |
//! | [`http_discover_harnesses`] | `GET /api/v1/supervisor/harnesses/discover` | `discoverHarnesses` |
//! | [`http_list_mcp_servers`] | `GET /api/v1/supervisor/mcp-servers` | `listMcpServers` |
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
    let mut turn = ferryx_foundation::task::spawn(async move {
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

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ResumeStreamQuery {
    #[serde(default)]
    pub(crate) after_seq: Option<u64>,
    #[serde(default)]
    pub(crate) supervisor_id: Option<String>,
}

/// `GET /api/v1/supervisor/chat/threads/{id}/stream?afterSeq&supervisorId`.
pub(crate) async fn http_resume_stream(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(thread_id): AxumPath<String>,
    query: Result<Query<ResumeStreamQuery>, QueryRejection>,
) -> Response {
    let (bot_id, op) = match query {
        Ok(Query(query)) => (
            Ok(query.supervisor_id),
            Ok(ChatOp::ResumeStream {
                thread_id,
                after_seq: query.after_seq,
            }),
        ),
        Err(_) => (Ok(None), Err("the query must be [afterSeq][&supervisorId]")),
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

/// `GET /api/v1/supervisor/mcp-servers`: the holder's configured external MCP servers
/// (env var names and `configured` only, never a secret; no write route exists on the device API).
pub(crate) async fn http_list_mcp_servers(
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
    let status =
        StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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
    >(bot, body, "the body must be {name, mediaType, data, ...}");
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

#[cfg(test)]
mod stream_and_mcp_tests {
    use super::*;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::sync::Mutex;

    const LIMIT: Duration = Duration::from_secs(10);

    struct Recorder {
        ops: Mutex<Vec<serde_json::Value>>,
    }

    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                ops: Mutex::new(Vec::new()),
            })
        }

        fn ops(&self) -> Vec<serde_json::Value> {
            self.ops.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl DeviceDispatch for Recorder {
        async fn run(&self, op: ChatOp) -> Result<serde_json::Value, RequestFailure> {
            let name = op.name();
            self.ops
                .lock()
                .unwrap()
                .push(serde_json::to_value(&op).expect("op json"));
            Ok(json!({ "answered": name }))
        }
    }

    struct TestGateway {
        _root: tempfile::TempDir,
        daemon: crate::daemon::server::DaemonServer,
        addr: SocketAddr,
        tasks: tokio::task::JoinSet<()>,
    }

    impl TestGateway {
        async fn start(dispatch: Arc<dyn DeviceDispatch>) -> Self {
            let root = tempfile::tempdir().expect("tempdir");
            let daemon = crate::daemon::server::DaemonServer::new_with_paths(
                Some(root.path().join("data/config")),
                Some(root.path().join("data/auth")),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let router = create_remote_router(daemon.remote_state().clone());
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn(async move { axum::serve(listener, router).await.expect("serve") });
            dispatch_for_test(Some((dispatch, LIMIT)));
            Self {
                _root: root,
                daemon,
                addr,
                tasks,
            }
        }

        fn state(&self) -> &Arc<RemoteGatewayState> {
            self.daemon.remote_state()
        }

        fn token(&self, permission: DevicePermission, scope: DeviceAccessScope) -> String {
            let auth = &self.state().auth_manager;
            let pin = auth.issue_test_grant(permission, scope).expect("pin");
            auth.exchange_pairing_code(&pin, "stream/mcp fixture")
                .expect("token")
                .0
        }

        fn owner_token(&self) -> String {
            let token = self.token(DevicePermission::Control, DeviceAccessScope::Machine);
            let device = self
                .state()
                .auth_manager
                .validate_token(&token)
                .expect("fixture device");
            self.state()
                .set_agent_control(true, Vec::new())
                .expect("enable fixture control");
            self.state().agent_control_policy.restrict_to([device.id]);
            token
        }

        async fn call(
            &self,
            method: reqwest::Method,
            path: &str,
            token: &str,
            body: Option<serde_json::Value>,
        ) -> (u16, serde_json::Value) {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(LIMIT)
                .build()
                .expect("client");
            let mut request = client
                .request(method, format!("http://{}{path}", self.addr))
                .bearer_auth(token);
            if let Some(body) = body {
                request = request.json(&body);
            }
            let response = tokio::time::timeout(LIMIT, request.send())
                .await
                .expect("bounded")
                .expect("response");
            let status = response.status().as_u16();
            (
                status,
                response.json().await.unwrap_or(serde_json::Value::Null),
            )
        }

        async fn stop(mut self) {
            crate::hub_runtime::stand_by_for_test(None);
            dispatch_for_test(None);
            self.tasks.shutdown().await;
        }
    }

    #[test]
    fn resume_stream_query_uses_camel_case_and_denies_unknown_fields() {
        let uri: axum::http::Uri = "/stream?afterSeq=42&supervisorId=work".parse().unwrap();
        let Query(parsed) = Query::<ResumeStreamQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(parsed.after_seq, Some(42));
        assert_eq!(parsed.supervisor_id.as_deref(), Some("work"));

        let empty_uri: axum::http::Uri = "/stream".parse().unwrap();
        let Query(empty) = Query::<ResumeStreamQuery>::try_from_uri(&empty_uri).unwrap();
        assert_eq!(empty.after_seq, None);
        assert_eq!(empty.supervisor_id, None);

        let snake_uri: axum::http::Uri = "/stream?after_seq=42".parse().unwrap();
        assert!(Query::<ResumeStreamQuery>::try_from_uri(&snake_uri).is_err());

        let unknown_uri: axum::http::Uri = "/stream?afterSeq=1&extra=1".parse().unwrap();
        assert!(Query::<ResumeStreamQuery>::try_from_uri(&unknown_uri).is_err());
    }

    #[tokio::test]
    async fn http_resume_stream_dispatches_and_enforces_auth_bot_and_standby() {
        let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
        let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
        let prev = crate::hub_runtime::set_hosted_state_for_test(Some(
            crate::hub_runtime::HostedBot::Bot(work),
        ));

        let recorder = Recorder::new();
        let gateway = TestGateway::start(recorder.clone()).await;
        let token = gateway.owner_token();
        let get = reqwest::Method::GET;

        let (status, body) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/chat/threads/thr-1/stream?afterSeq=7&supervisorId=work",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 200, "{body}");

        let (status, body) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/chat/threads/thr-1/stream",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 200, "{body}");

        assert_eq!(
            recorder.ops(),
            vec![
                json!({"op": "resumeStream", "threadId": "thr-1", "afterSeq": 7}),
                json!({"op": "resumeStream", "threadId": "thr-1"}),
            ]
        );

        // Unknown / snake_case query parameters are refused with 400 INVALID_REQUEST.
        let (status, body) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/chat/threads/thr-1/stream?after_seq=7",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["error"]["code"], "INVALID_REQUEST");

        // Foreign bot is refused with 409 SUPERVISOR_NOT_HOSTED.
        let (status, body) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/chat/threads/thr-1/stream?supervisorId=ops",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED
        );

        // Mirror device is refused with 403 even before query validation.
        let mirror = gateway.token(DevicePermission::Control, DeviceAccessScope::Mirror);
        let (status, _) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/chat/threads/thr-1/stream?after_seq=7",
                &mirror,
                None,
            )
            .await;
        assert_eq!(status, 403);

        // Standby refuses holder-only stream resume with 409 SUPERVISOR_STANDBY.
        crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
        let (status, body) = gateway
            .call(
                get,
                "/api/v1/supervisor/chat/threads/thr-1/stream?afterSeq=7",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body["error"]["code"],
            ferryx_hub::holder::SUPERVISOR_STANDBY
        );
        assert_eq!(recorder.ops().len(), 2);

        crate::hub_runtime::set_hosted_state_for_test(prev);
        gateway.stop().await;
    }

    #[tokio::test]
    async fn http_list_mcp_servers_dispatches_read_only_and_mounts_no_write_routes() {
        let _guard = crate::hub_runtime::HOSTED_TEST_LOCK.lock().await;
        let work = ferryx_hub::supervisor_home::SupervisorId::parse("work").unwrap();
        let prev = crate::hub_runtime::set_hosted_state_for_test(Some(
            crate::hub_runtime::HostedBot::Bot(work),
        ));

        let recorder = Recorder::new();
        let gateway = TestGateway::start(recorder.clone()).await;
        let token = gateway.owner_token();
        let get = reqwest::Method::GET;

        let (status, body) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/mcp-servers?supervisorId=work",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(recorder.ops(), vec![json!({"op": "listMcpServers"})]);

        // Foreign bot is refused with 409 SUPERVISOR_NOT_HOSTED.
        let (status, body) = gateway
            .call(
                get.clone(),
                "/api/v1/supervisor/mcp-servers?supervisorId=ops",
                &token,
                None,
            )
            .await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body["error"]["code"],
            crate::hub_runtime::SUPERVISOR_NOT_HOSTED
        );

        // No MCP write routes exist on the device API.
        for (method, path, payload) in [
            (
                reqwest::Method::POST,
                "/api/v1/supervisor/mcp-servers",
                Some(json!({"name": "bad", "url": "https://example.com"})),
            ),
            (
                reqwest::Method::PUT,
                "/api/v1/supervisor/mcp-servers",
                Some(json!({})),
            ),
            (
                reqwest::Method::DELETE,
                "/api/v1/supervisor/mcp-servers/s-1",
                None,
            ),
        ] {
            let (status, body) = gateway.call(method.clone(), path, &token, payload).await;
            assert!(
                matches!(status, 404 | 405),
                "{method} {path} must not be routed: {status} {body}"
            );
        }

        // Standby refuses with 409 SUPERVISOR_STANDBY.
        crate::hub_runtime::stand_by_for_test(Some(("mach-b", "Laptop B")));
        let (status, body) = gateway
            .call(get, "/api/v1/supervisor/mcp-servers", &token, None)
            .await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body["error"]["code"],
            ferryx_hub::holder::SUPERVISOR_STANDBY
        );
        assert_eq!(recorder.ops().len(), 1);

        crate::hub_runtime::set_hosted_state_for_test(prev);
        gateway.stop().await;
    }
}
