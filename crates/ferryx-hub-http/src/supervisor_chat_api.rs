//! HTTP endpoints for the supervisor chat History on the hub's loopback router: threads, their
//! detail and events. Chat itself runs in the supervisor's pane sessions. Every handler runs its op through [`crate::supervisor_chat::ops::run_op`] as `ChatCaller::Owner`, so
//! the holder gate and `requestId` idempotency apply here exactly as on every other entry point.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::http::HttpState;
use crate::supervisor::request::RequestFailure;
use crate::supervisor_chat::ops::{run_op, ChatCaller, ChatOp};
use crate::supervisor_chat::{CreateThreadInput, ThreadListQuery};

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/threads", get(list_threads).post(create_thread))
        .route("/threads/{id}", get(get_thread_detail))
        .route("/threads/{id}/children", post(create_child_thread))
        .route("/threads/{id}/events", get(list_thread_events))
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

#[cfg(all(test, unix))]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn http_supervisor_chat_history_reads_and_no_turn_or_standalone_page() {
        let pool = crate::storage::memory().await.expect("open in-memory db");
        let memory = crate::sync::MemoryStore::in_memory()
            .await
            .expect("open in-memory memory store");
        let app = crate::http::router(pool, memory, std::path::PathBuf::from("/nonexistent"));

        // 1. Register harness via HTTP
        let req = Request::builder()
            .method("POST")
            .uri("/api/supervisor/harnesses")
            .header("host", "127.0.0.1:4100")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "id": "http-sh",
                    "name": "HTTP Shell",
                    "kind": "custom",
                    "command": "/bin/sh",
                    "args": ["-c", "cat"],
                    "defaultModel": "sh-v1"
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // 2. Create supervisor chat thread via HTTP
        let req = Request::builder()
            .method("POST")
            .uri("/api/supervisor/chat/threads")
            .header("host", "127.0.0.1:4100")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "title": "HTTP Chat",
                    "harnessId": "http-sh",
                    "projectBinding": "repo:ferryx",
                    "hostId": "macbook"
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let tid = created["threadId"].as_str().unwrap().to_owned();

        // 3. The thread stays readable; the old turn route is gone with the chat turns.
        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/supervisor/chat/threads/{tid}"))
            .header("host", "127.0.0.1:4100")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/supervisor/chat/threads/{tid}/turns"))
            .header("host", "127.0.0.1:4100")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "prompt": "hello supervisor" }).to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 4. The standalone page is gone: the desktop and phone UIs are the only chat surfaces.
        let req = Request::builder()
            .method("GET")
            .uri("/supervisor")
            .header("host", "127.0.0.1:4100")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
