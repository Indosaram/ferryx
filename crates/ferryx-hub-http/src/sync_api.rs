//! HTTP API for multi-machine scoped memory and append-only session sync.
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::sync::{
    append_session_event, forget_memory, list_peer_cursors, list_session_events, merge_memories,
    merge_session_events, put_memory, query_memories, MemoryQuery, MemoryWriteInput,
    SessionEventInput, SyncedMemory, SyncedSessionEvent,
};
use crate::http::HttpState;

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/memories", get(get_memories).post(create_memory))
        .route("/memories/{id}", delete(remove_memory))
        .route("/memories/merge", post(post_merge_memories))
        .route("/sessions/events", get(get_events).post(post_event))
        .route("/sessions/events/merge", post(post_merge_events))
        .route("/peers", get(get_peers))
}

async fn get_memories(State(state): State<HttpState>, Query(q): Query<MemoryQuery>) -> Response {
    match query_memories(&state.memory, &q).await {
        Ok(memories) => Json(json!({ "memories": memories })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn create_memory(
    State(state): State<HttpState>,
    Json(input): Json<MemoryWriteInput>,
) -> Response {
    match put_memory(&state.memory, input).await {
        Ok(memory) => (StatusCode::CREATED, Json(json!({ "memory": memory }))).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForgetQuery {
    origin_host_id: Option<String>,
}

async fn remove_memory(
    State(state): State<HttpState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<ForgetQuery>,
) -> Response {
    let host = q.origin_host_id.as_deref().unwrap_or("local");
    match forget_memory(&state.memory, &id, host).await {
        Ok(true) => Json(json!({ "forgotten": true, "memoryId": id })).into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("memory not found: {id}") })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeMemoriesBody {
    peer_host_id: String,
    memories: Vec<SyncedMemory>,
}

async fn post_merge_memories(
    State(state): State<HttpState>,
    Json(body): Json<MergeMemoriesBody>,
) -> Response {
    match merge_memories(&state.memory, &body.peer_host_id, &body.memories).await {
        Ok(result) => Json(json!({ "result": result })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsQuery {
    thread_id: Option<String>,
    since_revision: Option<i64>,
    limit: Option<usize>,
}

async fn get_events(State(state): State<HttpState>, Query(q): Query<EventsQuery>) -> Response {
    match list_session_events(
        &state.pool,
        q.thread_id.as_deref(),
        q.since_revision.unwrap_or(0),
        q.limit.unwrap_or(100),
    )
    .await
    {
        Ok(events) => Json(json!({ "events": events })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn post_event(
    State(state): State<HttpState>,
    Json(input): Json<SessionEventInput>,
) -> Response {
    match append_session_event(&state.pool, input).await {
        Ok(event) => (StatusCode::CREATED, Json(json!({ "event": event }))).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeEventsBody {
    peer_host_id: String,
    events: Vec<SyncedSessionEvent>,
}

async fn post_merge_events(
    State(state): State<HttpState>,
    Json(body): Json<MergeEventsBody>,
) -> Response {
    match merge_session_events(&state.pool, &body.peer_host_id, &body.events).await {
        Ok(result) => Json(json!({ "result": result })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn get_peers(State(state): State<HttpState>) -> Response {
    match list_peer_cursors(&state.pool).await {
        Ok(peers) => Json(json!({ "peers": peers })).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}
