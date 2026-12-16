//! HTTP + WebSocket endpoints for the Unified Supervisor Chat Interface and built-in web UI.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::http::HttpState;
use crate::supervisor_chat::{self, CreateThreadInput, SendTurnInput, ThreadListQuery};
use crate::sync;

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/threads", get(list_threads).post(create_thread))
        .route("/threads/{id}", get(get_thread_detail))
        .route("/threads/{id}/turns", post(send_turn))
        .route("/threads/{id}/children", post(create_child_thread))
        .route("/threads/{id}/events", get(list_thread_events))
        .route("/threads/{id}/ws", get(ws_thread))
}

/// Serves the built-in self-contained Supervisor Chat web UI at `GET /supervisor`.
pub async fn ui_handler() -> Html<&'static str> {
    Html(include_str!("ui.html"))
}

fn err_response(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn list_threads(
    State(state): State<HttpState>,
    Query(query): Query<ThreadListQuery>,
) -> Response {
    match supervisor_chat::list_threads(&state.pool, &query).await {
        Ok(threads) => (StatusCode::OK, Json(json!({ "threads": threads }))).into_response(),
        Err(e) => err_response(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn create_thread(
    State(state): State<HttpState>,
    Json(input): Json<CreateThreadInput>,
) -> Response {
    match supervisor_chat::create_thread(&state.pool, input).await {
        Ok(thread) => (StatusCode::CREATED, Json(thread)).into_response(),
        Err(e) => err_response(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn create_child_thread(
    State(state): State<HttpState>,
    Path(parent_id): Path<String>,
    Json(mut input): Json<CreateThreadInput>,
) -> Response {
    input.parent_thread_id = Some(parent_id);
    match supervisor_chat::create_thread(&state.pool, input).await {
        Ok(thread) => (StatusCode::CREATED, Json(thread)).into_response(),
        Err(e) => err_response(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_thread_detail(
    State(state): State<HttpState>,
    Path(id): Path<String>,
) -> Response {
    match supervisor_chat::get_thread_detail(&state.pool, &id).await {
        Ok(Some(detail)) => (StatusCode::OK, Json(detail)).into_response(),
        Ok(None) => err_response(StatusCode::NOT_FOUND, format!("thread not found: {id}")),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn list_thread_events(
    State(state): State<HttpState>,
    Path(id): Path<String>,
) -> Response {
    match sync::list_session_events(&state.pool, Some(&id), 0, 200).await {
        Ok(events) => (StatusCode::OK, Json(json!({ "events": events }))).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn send_turn(
    State(state): State<HttpState>,
    Path(id): Path<String>,
    Json(input): Json<SendTurnInput>,
) -> Response {
    match supervisor_chat::send_turn(&state.pool, &id, input).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            err_response(status, msg)
        }
    }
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
