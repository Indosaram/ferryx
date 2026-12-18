//! HTTP + WebSocket endpoints for the Unified Supervisor Chat Interface on the hub's loopback
//! router. Every handler runs its op through [`super::ops::run_op`] as `ChatCaller::Owner`, so
//! the holder gate and `requestId` idempotency apply here exactly as on every other entry point.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::ops::{run_op, ChatCaller, ChatOp};
use crate::http::HttpState;
use crate::supervisor::request::RequestFailure;
use crate::supervisor_chat::{self, CreateThreadInput, SendTurnInput, ThreadListQuery};

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/threads", get(list_threads).post(create_thread))
        .route("/threads/{id}", get(get_thread_detail))
        .route(
            "/threads/{id}/turns",
            post(send_turn).layer(DefaultBodyLimit::max(supervisor_chat::SEND_TURN_BODY_MAX)),
        )
        .route("/threads/{id}/children", post(create_child_thread))
        .route("/threads/{id}/events", get(list_thread_events))
        .route("/threads/{id}/ws", get(ws_thread))
}

/// The refusal as `{code, status, message, error}` (plus the holder on SUPERVISOR_STANDBY).
fn failure_response(failure: RequestFailure) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = failure.to_json();
    body["error"] = json!(failure.message);
    (status, Json(body)).into_response()
}

async fn answer(state: &HttpState, op: ChatOp, success: StatusCode) -> Response {
    match run_op(&state.pool, &state.memory, op, ChatCaller::Owner).await {
        Ok(value) => (success, Json(value)).into_response(),
        Err(failure) => failure_response(failure),
    }
}

async fn list_threads(
    State(state): State<HttpState>,
    Query(query): Query<ThreadListQuery>,
) -> Response {
    answer(&state, ChatOp::ListThreads { query }, StatusCode::OK).await
}

async fn create_thread(
    State(state): State<HttpState>,
    Json(input): Json<CreateThreadInput>,
) -> Response {
    answer(&state, ChatOp::CreateThread { input }, StatusCode::CREATED).await
}

async fn create_child_thread(
    State(state): State<HttpState>,
    Path(parent_thread_id): Path<String>,
    Json(input): Json<CreateThreadInput>,
) -> Response {
    let op = ChatOp::CreateChildThread {
        parent_thread_id,
        input,
    };
    answer(&state, op, StatusCode::CREATED).await
}

async fn get_thread_detail(
    State(state): State<HttpState>,
    Path(thread_id): Path<String>,
) -> Response {
    answer(&state, ChatOp::ThreadDetail { thread_id }, StatusCode::OK).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsQuery {
    #[serde(default)]
    since_revision: i64,
    limit: Option<usize>,
}

async fn list_thread_events(
    State(state): State<HttpState>,
    Path(thread_id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let op = ChatOp::ThreadEvents {
        thread_id,
        since_revision: query.since_revision,
        limit: query.limit,
    };
    answer(&state, op, StatusCode::OK).await
}

async fn send_turn(
    State(state): State<HttpState>,
    Path(thread_id): Path<String>,
    Json(input): Json<SendTurnInput>,
) -> Response {
    answer(
        &state,
        ChatOp::SendTurn { thread_id, input },
        StatusCode::OK,
    )
    .await
}

async fn ws_thread(Path(id): Path<String>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(move |socket| serve_ws_thread(socket, id))
}

async fn serve_ws_thread(mut socket: WebSocket, thread_id: String) {
    let mut rx = supervisor_chat::chat_bus().subscribe();
    while let Ok(evt) = rx.recv().await {
        if evt.thread_id != thread_id && evt.parent_thread_id.as_deref() != Some(thread_id.as_str())
        {
            continue;
        }
        let Ok(payload) = serde_json::to_string(&evt) else {
            continue;
        };
        if socket.send(Message::Text(payload.into())).await.is_err() {
            break;
        }
    }
}
