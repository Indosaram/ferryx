//! HTTP + WebSocket endpoints for the Unified Supervisor Chat Interface on the hub's loopback
//! router. Every handler runs its op through [`crate::supervisor_chat::ops::run_op`] as `ChatCaller::Owner`, so
//! the holder gate and `requestId` idempotency apply here exactly as on every other entry point.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::http::HttpState;
use crate::supervisor::request::RequestFailure;
use crate::supervisor_chat::ops::{run_op, ActivityState, ChatCaller, ChatEvent, ChatOp};
use crate::supervisor_chat::{self, CreateThreadInput, SendTurnInput, ThreadListQuery};

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/threads", get(list_threads).post(create_thread))
        .route("/threads/{id}", get(get_thread_detail))
        .route(
            "/threads/{id}/turns",
            post(send_turn).layer(DefaultBodyLimit::max(supervisor_chat::SEND_TURN_BODY_MAX)),
        )
        .route("/threads/{id}/turns/{request_id}/cancel", post(cancel_turn))
        .route("/threads/{id}/stream", get(resume_stream))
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

async fn cancel_turn(
    State(state): State<HttpState>,
    Path((thread_id, request_id)): Path<(String, String)>,
) -> Response {
    answer(
        &state,
        ChatOp::CancelTurn {
            thread_id,
            request_id,
        },
        StatusCode::OK,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
struct StreamResumeQuery {
    #[serde(default, alias = "afterSeq")]
    after_seq: Option<u64>,
}

async fn resume_stream(
    State(state): State<HttpState>,
    Path(thread_id): Path<String>,
    Query(query): Query<StreamResumeQuery>,
) -> Response {
    answer(
        &state,
        ChatOp::ResumeStream {
            thread_id,
            after_seq: query.after_seq,
        },
        StatusCode::OK,
    )
    .await
}

async fn ws_thread(
    Path(id): Path<String>,
    Query(query): Query<StreamResumeQuery>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let scope = crate::running_bot::BotScope::current();
    ws.on_upgrade(move |socket| async move {
        scope
            .scope(serve_ws_thread(socket, id, query.after_seq))
            .await;
    })
}

fn live_event_matches_thread(event: &ChatEvent, thread_id: &str) -> bool {
    match event {
        ChatEvent::TurnUser {
            thread_id: tid,
            parent_thread_id,
            ..
        }
        | ChatEvent::TurnAssistant {
            thread_id: tid,
            parent_thread_id,
            ..
        }
        | ChatEvent::TurnError {
            thread_id: tid,
            parent_thread_id,
            ..
        }
        | ChatEvent::TurnCancelled {
            thread_id: tid,
            parent_thread_id,
            ..
        } => tid == thread_id || parent_thread_id.as_deref() == Some(thread_id),
        ChatEvent::TurnDelta { thread_id: tid, .. }
        | ChatEvent::ActivityChanged { thread_id: tid, .. }
        | ChatEvent::ToolCallUpdated { thread_id: tid, .. } => tid == thread_id,
        ChatEvent::OutboxChanged { .. } | ChatEvent::MemoryChanged { .. } => false,
    }
}

async fn send_chat_event(socket: &mut WebSocket, event: &ChatEvent) -> bool {
    let Ok(payload) = serde_json::to_string(event) else {
        return true;
    };
    socket.send(Message::Text(payload.into())).await.is_ok()
}

fn event_seq_key(event: &ChatEvent) -> Option<(&str, u64)> {
    match event {
        ChatEvent::TurnDelta { turn_id, seq, .. }
        | ChatEvent::ToolCallUpdated { turn_id, seq, .. } => Some((turn_id.as_str(), *seq)),
        _ => None,
    }
}

fn live_event_turn_id(event: &ChatEvent) -> Option<&str> {
    match event {
        ChatEvent::TurnDelta { turn_id, .. }
        | ChatEvent::ToolCallUpdated { turn_id, .. }
        | ChatEvent::ActivityChanged { turn_id, .. }
        | ChatEvent::TurnAssistant { turn_id, .. } => Some(turn_id.as_str()),
        ChatEvent::TurnCancelled { turn_id, .. } | ChatEvent::TurnError { turn_id, .. } => {
            turn_id.as_deref()
        }
        _ => None,
    }
}

fn terminal_event_turn_id(event: &ChatEvent) -> Option<&str> {
    match event {
        ChatEvent::TurnAssistant { turn_id, .. } => Some(turn_id.as_str()),
        ChatEvent::TurnCancelled { turn_id, .. } | ChatEvent::TurnError { turn_id, .. } => {
            turn_id.as_deref()
        }
        _ => None,
    }
}

struct WsReplayCursor {
    last_sent_seq: u64,
    active_stream_id: Option<String>,
    active_turn_id: Option<String>,
    seen_event_seqs: std::collections::HashMap<String, u64>,
    seen_terminal_turns: std::collections::HashSet<String>,
}

impl WsReplayCursor {
    fn new(after_seq: Option<u64>) -> Self {
        Self {
            last_sent_seq: after_seq.unwrap_or(0),
            active_stream_id: None,
            active_turn_id: None,
            seen_event_seqs: std::collections::HashMap::new(),
            seen_terminal_turns: std::collections::HashSet::new(),
        }
    }

    fn note_terminal(&mut self, turn_id: &str) {
        if self.seen_terminal_turns.len() >= 64 {
            self.seen_terminal_turns.clear();
        }
        self.seen_terminal_turns.insert(turn_id.to_owned());
        self.last_sent_seq = 0;
        if self.active_turn_id.as_deref() == Some(turn_id) {
            self.active_turn_id = None;
        }
    }
}

async fn replay_missed_frames(
    socket: &mut WebSocket,
    thread_id: &str,
    after_seq: Option<u64>,
    cursor: &mut WsReplayCursor,
    emit_setting_up: bool,
) -> bool {
    let snapshot = supervisor_chat::cancel::resume_stream(thread_id, after_seq);
    if snapshot.stream_id.is_some() && cursor.active_stream_id != snapshot.stream_id {
        if cursor.active_stream_id.is_some() {
            cursor.last_sent_seq = 0;
        }
        cursor.active_stream_id = snapshot.stream_id.clone();
    }
    if let Some(turn_id) = snapshot.turn_id.as_deref() {
        if cursor.active_turn_id.as_deref() != Some(turn_id) {
            cursor.active_turn_id = Some(turn_id.to_owned());
        }
    }
    if emit_setting_up && snapshot.state == "setting_up" && snapshot.frames.is_empty() {
        if let Some(turn_id) = snapshot.turn_id {
            let setting_up = ChatEvent::ActivityChanged {
                thread_id: thread_id.to_owned(),
                turn_id,
                state: ActivityState::Thinking,
                label: None,
            };
            if !send_chat_event(socket, &setting_up).await {
                return false;
            }
        }
    }
    if snapshot.gap && after_seq.is_some_and(|after| after > snapshot.last_seq) {
        cursor.last_sent_seq = 0;
    }
    for frame in snapshot.frames {
        if frame.seq <= cursor.last_sent_seq {
            continue;
        }
        if let Some((turn_id, seq)) = event_seq_key(&frame.event) {
            if cursor
                .seen_event_seqs
                .get(turn_id)
                .is_some_and(|seen| seq <= *seen)
            {
                cursor.last_sent_seq = cursor.last_sent_seq.max(frame.seq);
                continue;
            }
        }
        if let Some(turn_id) = terminal_event_turn_id(&frame.event) {
            if cursor.seen_terminal_turns.contains(turn_id) {
                cursor.last_sent_seq = cursor.last_sent_seq.max(frame.seq);
                continue;
            }
        }
        if !send_chat_event(socket, &frame.event).await {
            return false;
        }
        if let Some((turn_id, seq)) = event_seq_key(&frame.event) {
            let entry = cursor
                .seen_event_seqs
                .entry(turn_id.to_owned())
                .or_insert(0);
            *entry = (*entry).max(seq);
        }
        if let Some(turn_id) = terminal_event_turn_id(&frame.event) {
            cursor.note_terminal(turn_id);
        } else {
            cursor.last_sent_seq = frame.seq;
        }
    }
    if snapshot.state != "idle" {
        cursor.last_sent_seq = cursor.last_sent_seq.max(snapshot.last_seq);
    }
    true
}

async fn serve_ws_thread(mut socket: WebSocket, thread_id: String, after_seq: Option<u64>) {
    // Subscribe to both buses BEFORE reading StreamReplayStore so frames emitted during replay
    // cannot slip between snapshot and live streaming.
    let mut chat_rx = supervisor_chat::chat_bus().subscribe();
    let mut live_rx = supervisor_chat::cancel::live_bus().subscribe();
    let mut cursor = WsReplayCursor::new(after_seq);

    if !replay_missed_frames(&mut socket, &thread_id, after_seq, &mut cursor, true).await {
        return;
    }

    let mut chat_open = true;
    let mut live_open = true;
    while chat_open || live_open {
        tokio::select! {
            // Live frames before chat events: a turn's terminal event is sent after everything it
            // streamed. The socket goes first so a busy stream cannot hold up its close.
            biased;
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(_)) => {}
            },
            res = live_rx.recv(), if live_open => match res {
                Ok(evt) => {
                    if !live_event_matches_thread(&evt, &thread_id) {
                        continue;
                    }
                    if let Some(turn_id) = live_event_turn_id(&evt) {
                        if cursor.active_turn_id.as_deref() != Some(turn_id) {
                            cursor.active_turn_id = Some(turn_id.to_owned());
                            cursor.last_sent_seq = 0;
                        }
                    }
                    if let Some((turn_id, seq)) = event_seq_key(&evt) {
                        let entry = cursor
                            .seen_event_seqs
                            .entry(turn_id.to_owned())
                            .or_insert(0);
                        if seq <= *entry {
                            continue;
                        }
                        *entry = seq;
                    }
                    if let Some(turn_id) = terminal_event_turn_id(&evt) {
                        if cursor.seen_terminal_turns.contains(turn_id) {
                            continue;
                        }
                    }
                    if !send_chat_event(&mut socket, &evt).await {
                        break;
                    }
                    if let Some(turn_id) = terminal_event_turn_id(&evt) {
                        cursor.note_terminal(turn_id);
                    } else if event_seq_key(&evt).is_some() {
                        cursor.last_sent_seq = cursor.last_sent_seq.saturating_add(1);
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    if !replay_missed_frames(
                        &mut socket,
                        &thread_id,
                        Some(cursor.last_sent_seq),
                        &mut cursor,
                        false,
                    )
                    .await
                    {
                        break;
                    }
                }
                Err(RecvError::Closed) => live_open = false,
            },
            res = chat_rx.recv(), if chat_open => match res {
                Ok(evt) => {
                    if evt.thread_id != thread_id
                        && evt.parent_thread_id.as_deref() != Some(thread_id.as_str())
                    {
                        continue;
                    }
                    let is_terminal = matches!(
                        evt.event_type.as_str(),
                        "turn_assistant" | "turn_cancelled" | "turn_error"
                    );
                    if is_terminal {
                        if let Some(tid) = evt.turn_id.as_deref() {
                            if cursor.seen_terminal_turns.contains(tid) {
                                continue;
                            }
                            cursor.note_terminal(tid);
                        } else {
                            cursor.last_sent_seq = 0;
                        }
                    }
                    let Ok(payload) = serde_json::to_string(&evt) else {
                        continue;
                    };
                    if socket.send(Message::Text(payload.into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    if !replay_missed_frames(
                        &mut socket,
                        &thread_id,
                        Some(cursor.last_sent_seq),
                        &mut cursor,
                        false,
                    )
                    .await
                    {
                        break;
                    }
                }
                Err(RecvError::Closed) => chat_open = false,
            },
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn http_supervisor_chat_round_trip_and_no_standalone_page() {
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

        // 3. Send turn via HTTP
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
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let turn_res: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(turn_res["assistantTurn"]["content"]
            .as_str()
            .unwrap()
            .contains("hello supervisor"));
        assert_eq!(turn_res["stamp"]["harnessId"].as_str(), Some("http-sh"));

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
