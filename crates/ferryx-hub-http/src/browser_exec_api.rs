//! HTTP API for autonomous browser execution and session lifecycle management:
//! - `POST   /api/browser/exec`
//! - `GET    /api/browser/sessions`
//! - `GET    /api/browser/sessions/{id}`
//! - `DELETE /api/browser/sessions/{id}`
//! - `POST   /api/browser/sessions/{id}/resume`
//! - `POST   /api/browser/sessions/{id}/steer`
//! - `POST   /api/browser/sessions/{id}/queue`
//! - `POST   /api/browser/sessions/{id}/stop`
//! - `POST   /api/browser/sessions/{id}/archive`

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::browser_exec::{
    BrowserExecEngine, BrowserExecRequest, BrowserExecSessionStore, BrowserExecStatus,
    BrowserExecTurnContext, BrowserExecTurnRunner, TurnCancelReceiver, TurnOutcome,
};
use crate::error::{HubError, Result};
use crate::http::HttpState;

/// Fallback runner used only if `BrowserBridgeConfig::from_env()` fails during router setup.
struct UnavailableBridgeRunner {
    reason: String,
}

#[async_trait]
impl BrowserExecTurnRunner for UnavailableBridgeRunner {
    async fn run_turn(
        &self,
        _ctx: BrowserExecTurnContext,
        _cancel: TurnCancelReceiver,
    ) -> Result<TurnOutcome> {
        Err(HubError::message(self.reason.clone()))
    }
}

/// Builds the default Hub [`BrowserExecEngine`] backed by `<data>/browser/exec-sessions.json`
/// and the local desktop browser bridge.
pub fn default_engine() -> Arc<BrowserExecEngine> {
    let store = match BrowserExecSessionStore::open_default() {
        Ok(store) => Arc::new(store),
        Err(err) => {
            tracing::warn!(%err, "failed to open durable browser exec session store; falling back to in-memory store");
            Arc::new(BrowserExecSessionStore::in_memory())
        }
    };
    match BrowserExecEngine::with_default_bridge(Arc::clone(&store)) {
        Ok(engine) => Arc::new(engine),
        Err(err) => {
            tracing::warn!(%err, "browser bridge unavailable for browser exec; requests will report bridge unavailable");
            Arc::new(BrowserExecEngine::new(
                store,
                Arc::new(UnavailableBridgeRunner {
                    reason: format!("browser bridge unavailable: {err}"),
                }),
            ))
        }
    }
}

pub fn router() -> Router<HttpState> {
    Router::new()
        .route("/exec", post(post_exec))
        .route("/sessions", get(list_sessions))
        .route(
            "/sessions/{id}",
            get(get_session).delete(delete_session),
        )
        .route("/sessions/{id}/resume", post(resume_session))
        .route("/sessions/{id}/steer", post(steer_session))
        .route("/sessions/{id}/queue", post(queue_session))
        .route("/sessions/{id}/stop", post(stop_session))
        .route("/sessions/{id}/archive", post(archive_session))
}

fn error_response(err: HubError) -> Response {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    let (status, code) = match &err {
        HubError::Config(_) => (StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
        _ if lower.contains("not found") => (StatusCode::NOT_FOUND, "SESSION_NOT_FOUND"),
        _ if lower.contains("archived") => (StatusCode::FORBIDDEN, "SESSION_ARCHIVED"),
        _ if lower.contains("is busy:") => (StatusCode::CONFLICT, "SESSION_BUSY"),
        _ if lower.contains("queue is full") || lower.contains("no pending work") => {
            (StatusCode::BAD_REQUEST, "INVALID_REQUEST")
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "HUB_EXEC_FAILED"),
    };
    (
        status,
        Json(json!({
            "ok": false,
            "code": code,
            "message": msg,
        })),
    )
        .into_response()
}

async fn post_exec(
    State(state): State<HttpState>,
    Json(request): Json<BrowserExecRequest>,
) -> Response {
    match state.browser_exec.execute(request).await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": session.status != BrowserExecStatus::Failed,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ListSessionsQuery {
    limit: Option<usize>,
    offset: Option<usize>,
    include_archived: Option<bool>,
    include_unsaved: Option<bool>,
    host: Option<String>,
}

async fn list_sessions(
    State(state): State<HttpState>,
    Query(query): Query<ListSessionsQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(20);
    let offset = query.offset.unwrap_or(0);
    let include_archived = query.include_archived.unwrap_or(false);
    let include_unsaved = query.include_unsaved.unwrap_or(false);
    match state.browser_exec.list_sessions_filtered(
        limit,
        offset,
        include_archived,
        include_unsaved,
        query.host.as_deref(),
    ) {
        Ok(list) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "sessions": list.sessions,
                "total": list.total,
                "limit": list.limit,
                "offset": list.offset,
                "hasMore": list.has_more,
                "saveSessionsDefault": list.save_sessions_default,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

async fn get_session(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    match state.browser_exec.inspect_session(&id) {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

async fn delete_session(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    match state.browser_exec.delete_session_async(&id).await {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "deleted": true,
                "sessionId": id,
            })),
        )
            .into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "code": "SESSION_NOT_FOUND",
                "message": format!("browser exec session `{id}` not found"),
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ResumeBody {
    prompt: Option<String>,
    #[allow(dead_code)]
    host: Option<String>,
}

async fn resume_session(
    State(state): State<HttpState>,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: ResumeBody = if body.iter().all(|b| b.is_ascii_whitespace()) {
        ResumeBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "ok": false,
                        "code": "INVALID_REQUEST",
                        "message": format!("invalid JSON body: {err}"),
                    })),
                )
                    .into_response();
            }
        }
    };
    match state.browser_exec.resume_and_run(&id, parsed.prompt).await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": session.status != BrowserExecStatus::Failed,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptBody {
    prompt: String,
    #[allow(dead_code)]
    host: Option<String>,
}

async fn steer_session(
    State(state): State<HttpState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<PromptBody>,
) -> Response {
    match state.browser_exec.steer_session_async(&id, body.prompt).await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

async fn queue_session(
    State(state): State<HttpState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<PromptBody>,
) -> Response {
    match state.browser_exec.queue_session_async(&id, body.prompt).await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

async fn stop_session(State(state): State<HttpState>, UrlPath(id): UrlPath<String>) -> Response {
    match state.browser_exec.stop_session_async(&id).await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

async fn archive_session(
    State(state): State<HttpState>,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match state.browser_exec.archive_session_async(&id).await {
        Ok(session) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "session": session,
            })),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    struct TestRunner;

    #[async_trait]
    impl BrowserExecTurnRunner for TestRunner {
        async fn run_turn(
            &self,
            ctx: BrowserExecTurnContext,
            _cancel: TurnCancelReceiver,
        ) -> Result<TurnOutcome> {
            let prompt = ctx.instructions.user_prompt;
            if prompt.contains("FAIL_TURN") {
                return Err(HubError::message("simulated turn failure"));
            }
            if prompt.contains("PAUSE_FOR_USER") {
                return Ok(TurnOutcome::WaitingUser {
                    message: "waiting for user".into(),
                    active_tab_id: Some("tab-7".into()),
                    steps: Vec::new(),
                });
            }
            Ok(TurnOutcome::Completed {
                answer: format!("ok:{prompt}"),
                active_tab_id: Some("tab-7".into()),
                steps: Vec::new(),
            })
        }
    }

    fn req(method: &str, uri: &str, body: Option<Value>) -> Request<Body> {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:9119")
            .header("content-type", "application/json");
        builder
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap()
    }

    async fn json_body(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 256)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn browser_exec_and_session_routes_mount_and_round_trip() {
        let pool = crate::storage::memory().await.unwrap();
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let engine = Arc::new(BrowserExecEngine::new(store, Arc::new(TestRunner)));
        let app = crate::http::router_with_browser_exec(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool),
            std::path::PathBuf::from("/nonexistent"),
            engine,
        );

        // POST /api/browser/exec
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                "/api/browser/exec",
                Some(json!({
                    "prompt": "PAUSE_FOR_USER verify login",
                    "profile": "work",
                    "host": "local",
                    "saveSession": true
                })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let created = json_body(resp).await;
        assert_eq!(created["ok"], true);
        assert_eq!(created["session"]["status"], "waiting_user");
        let id = created["session"]["id"].as_str().unwrap().to_owned();

        // GET /api/browser/sessions
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/browser/sessions?host=local", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let list = json_body(resp).await;
        assert_eq!(list["total"], 1);
        assert_eq!(list["sessions"][0]["id"], id);

        // GET /api/browser/sessions/{id}
        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/api/browser/sessions/{id}"), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["session"]["id"], id);

        // POST /api/browser/sessions/{id}/resume
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                &format!("/api/browser/sessions/{id}/resume"),
                Some(json!({ "prompt": "finish check" })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resumed = json_body(resp).await;
        assert_eq!(resumed["session"]["status"], "completed");
        assert_eq!(resumed["session"]["lastAnswer"], "ok:finish check");

        // POST /api/browser/sessions/{id}/queue & steer & stop & archive
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                &format!("/api/browser/sessions/{id}/queue"),
                Some(json!({ "prompt": "queued step" })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["session"]["queuedPrompts"][0], "queued step");

        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                &format!("/api/browser/sessions/{id}/steer"),
                Some(json!({ "prompt": "urgent steer" })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["session"]["steerPrompt"], "urgent steer");

        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                &format!("/api/browser/sessions/{id}/stop"),
                Some(json!({})),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["session"]["status"], "stopped");

        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                &format!("/api/browser/sessions/{id}/archive"),
                Some(json!({})),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["session"]["status"], "archived");

        // DELETE /api/browser/sessions/{id}
        let resp = app
            .clone()
            .oneshot(req("DELETE", &format!("/api/browser/sessions/{id}"), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["deleted"], true);

        // Missing session returns 404 SESSION_NOT_FOUND
        let resp = app
            .oneshot(req("GET", &format!("/api/browser/sessions/{id}"), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(json_body(resp).await["code"], "SESSION_NOT_FOUND");
    }

    #[tokio::test]
    async fn resume_and_exec_report_ok_false_on_failed_turns_and_reject_remote_host_or_private_save(
    ) {
        let pool = crate::storage::memory().await.unwrap();
        let store = Arc::new(BrowserExecSessionStore::in_memory());
        let engine = Arc::new(BrowserExecEngine::new(store, Arc::new(TestRunner)));
        let app = crate::http::router_with_browser_exec(
            pool.clone(),
            crate::sync::MemoryStore::from_hub_pool(pool),
            std::path::PathBuf::from("/nonexistent"),
            engine,
        );

        // Remote host fails closed with HTTP 400 INVALID_REQUEST.
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                "/api/browser/exec",
                Some(json!({
                    "prompt": "check remote",
                    "host": "air"
                })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = json_body(resp).await;
        assert_eq!(body["ok"], false);
        assert_eq!(body["code"], "INVALID_REQUEST");

        // Private profile with saveSession=true fails closed with HTTP 400 INVALID_REQUEST.
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                "/api/browser/exec",
                Some(json!({
                    "prompt": "secret",
                    "profile": "Private",
                    "saveSession": true
                })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(resp).await["code"], "INVALID_REQUEST");

        // Start a session that pauses, then resume it with a failing turn -> ok must be false.
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                "/api/browser/exec",
                Some(json!({
                    "prompt": "PAUSE_FOR_USER step",
                    "profile": "work"
                })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let id = json_body(resp).await["session"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        let resp = app
            .oneshot(req(
                "POST",
                &format!("/api/browser/sessions/{id}/resume"),
                Some(json!({ "prompt": "FAIL_TURN now" })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resumed = json_body(resp).await;
        assert_eq!(resumed["ok"], false);
        assert_eq!(resumed["session"]["status"], "failed");
    }
}
