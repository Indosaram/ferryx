//! Dedicated browser handoff wire routes (`browserHandoffV1`).
//!
//! - `POST /api/v1/browser/{browserId}/request-help`
//! - `POST /api/v1/browser/{browserId}/done-handoff`
//! - `GET  /api/v1/browser/{browserId}/handoff-status`
//!
//! Every route enforces bearer/device authentication + `DevicePermission::Control` and returns
//! `Cache-Control: no-store` on all responses (both success and error).

use super::*;
use axum::body::Bytes;
use axum::http::HeaderValue;
pub use ferryx_daemon_client::remote::server::browser_routes::BROWSER_HANDOFF_CAPABILITY;

/// Event emitted over `/api/v1/events` (both mirror and machine domains) whenever a browser
/// handoff transitions (`pending`, `completed`, `cancelled`).
pub const BROWSER_HANDOFF_CHANGED_EVENT: &str = "browserHandoffChanged";

const MAX_HANDOFF_REASON_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserHandoffStatus {
    Idle,
    Pending,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHandoffRecord {
    pub request_id: String,
    pub browser_id: String,
    pub status: BrowserHandoffStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub agent_controlled: bool,
    pub requested_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRequestHelpBody {
    pub reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDoneHandoffBody {
    #[serde(default)]
    pub outcome: Option<String>,
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn handoff_json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn handoff_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let mut response = machine_error_with_details(status, code, message, serde_json::Map::new());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn handoff_backend_error_response(err: RemoteBrowserError) -> Response {
    match err {
        RemoteBrowserError::NotFound(msg) => handoff_error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            &sanitize_public_string(&msg),
        ),
        other => {
            let (status, code, message) = browser_error_parts(other);
            handoff_error_response(status, code.unwrap_or("BROWSER_EXECUTION_FAILED"), &message)
        }
    }
}

#[allow(clippy::result_large_err)]
async fn authenticate_browser_handoff_control(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Response> {
    let device = authenticate_bearer(state, headers)
        .await
        .map_err(|(status, message)| handoff_error_response(status, "UNAUTHORIZED", &message))?;
    if device.permission != DevicePermission::Control {
        return Err(handoff_error_response(
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN",
            "browser handoff requires a Control device",
        ));
    }
    Ok(device)
}

#[allow(clippy::result_large_err)]
async fn lookup_authorized_session(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    browser_id: &str,
) -> Result<Option<crate::remote::browser_backend::RemoteBrowserSessionSummary>, Response> {
    let scope = if is_machine_control(device) {
        DesktopScope {
            workspace_id: String::new(),
            worktree_slug: String::new(),
        }
    } else {
        let Some(scope) = browser_scope_of(state, browser_id) else {
            return Ok(None);
        };
        scope
    };
    let sessions = state
        .browser_backend()
        .list_sessions(&scope)
        .await
        .map_err(handoff_backend_error_response)?;
    Ok(sessions
        .into_iter()
        .find(|session| session.browser_id == browser_id)
        .map(sanitize_session_summary))
}

/// `POST /api/v1/browser/{browserId}/request-help`
///
/// Initiates a human handoff on `browserId` with an explicit `reason`, bridges to desktop
/// `BrowserCliRequest::RequestHelp` / `browser::agent::service::request_help`, records the
/// pending handoff in gateway state, and broadcasts `browserHandoffChanged` to remote clients.
pub async fn browser_request_help(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(browser_id): AxumPath<String>,
    body: Result<Json<BrowserRequestHelpBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match authenticate_browser_handoff_control(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };

    let browser_id = browser_id.trim().to_string();
    if browser_id.is_empty() {
        return handoff_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMS",
            "browserId must be non-empty",
        );
    }

    let Json(body) = match body {
        Ok(parsed) => parsed,
        Err(rejection) => {
            return handoff_error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_PARAMS",
                &sanitize_public_string(&rejection.body_text()),
            );
        }
    };

    let reason = body.reason.trim();
    if reason.is_empty() {
        return handoff_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMS",
            "reason must be a non-empty string",
        );
    }
    if reason.len() > MAX_HANDOFF_REASON_BYTES {
        return handoff_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMS",
            "reason exceeds maximum length of 512 bytes",
        );
    }

    let session = match lookup_authorized_session(&state, &device, &browser_id).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return handoff_error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "browser session not found in shared inventory",
            );
        }
        Err(response) => return response,
    };

    if let Err(err) = state
        .browser_backend()
        .request_help(&browser_id, reason)
        .await
    {
        return handoff_backend_error_response(err);
    }

    let now = now_epoch_ms();
    let record = BrowserHandoffRecord {
        request_id: format!("handoff_{}", uuid::Uuid::new_v4()),
        browser_id: session.browser_id,
        status: BrowserHandoffStatus::Pending,
        reason: Some(sanitize_public_string(reason)),
        title: session.title,
        url: session.url,
        agent_controlled: false,
        requested_at_ms: now,
        updated_at_ms: now,
        resolved_by: None,
    };

    state.set_browser_handoff(record.clone());
    if let Ok(payload) = serde_json::to_value(&record) {
        state.emit_remote_event(BROWSER_HANDOFF_CHANGED_EVENT, payload);
    }

    handoff_json_response(StatusCode::OK, &record)
}

/// `POST /api/v1/browser/{browserId}/done-handoff`
///
/// Completes or cancels a browser handoff:
/// - `outcome: "complete"` (default): resumes agent control (`agentControlled: true`).
/// - `outcome: "cancel"`: revokes the agent/driver lease (`agentControlled: false`) consistently
///   with `DESKTOP_RECLAIMED`.
pub async fn browser_done_handoff(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(browser_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let device = match authenticate_browser_handoff_control(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };

    let browser_id = browser_id.trim().to_string();
    if browser_id.is_empty() {
        return handoff_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMS",
            "browserId must be non-empty",
        );
    }

    let parsed_body: BrowserDoneHandoffBody = if body.is_empty() {
        BrowserDoneHandoffBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return handoff_error_response(
                    StatusCode::BAD_REQUEST,
                    "INVALID_PARAMS",
                    &sanitize_public_string(&format!("invalid JSON body: {err}")),
                );
            }
        }
    };

    let outcome = parsed_body
        .outcome
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("complete");
    let cancel = match outcome {
        "complete" => false,
        "cancel" => true,
        _ => {
            return handoff_error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_PARAMS",
                "outcome must be \"complete\" or \"cancel\"",
            );
        }
    };

    let existing = state.get_browser_handoff(&browser_id);
    let session = match lookup_authorized_session(&state, &device, &browser_id).await {
        Ok(session) => session,
        Err(response) => return response,
    };

    if session.is_none() && (existing.is_none() || !is_machine_control(&device)) {
        return handoff_error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "browser session not found in shared inventory",
        );
    }

    if let Err(err) = state
        .browser_backend()
        .done_handoff(&browser_id, cancel)
        .await
    {
        return handoff_backend_error_response(err);
    }

    if cancel {
        // Revoke active driver lease consistently with DESKTOP_RECLAIMED so remote clients
        // observe immediate lease revocation and agentControlled: false.
        let _ = state
            .admission_controller
            .broker
            .reclaim_desktop(&browser_id);
    }

    let now = now_epoch_ms();
    let record = BrowserHandoffRecord {
        request_id: existing
            .as_ref()
            .map(|r| r.request_id.clone())
            .unwrap_or_else(|| format!("handoff_{}", uuid::Uuid::new_v4())),
        browser_id: browser_id.clone(),
        status: if cancel {
            BrowserHandoffStatus::Cancelled
        } else {
            BrowserHandoffStatus::Completed
        },
        reason: existing.as_ref().and_then(|r| r.reason.clone()),
        title: session
            .as_ref()
            .and_then(|s| s.title.clone())
            .or_else(|| existing.as_ref().and_then(|r| r.title.clone())),
        url: session
            .as_ref()
            .and_then(|s| s.url.clone())
            .or_else(|| existing.as_ref().and_then(|r| r.url.clone())),
        agent_controlled: !cancel,
        requested_at_ms: existing.as_ref().map(|r| r.requested_at_ms).unwrap_or(now),
        updated_at_ms: now,
        resolved_by: Some(device.id),
    };

    state.set_browser_handoff(record.clone());
    if let Ok(payload) = serde_json::to_value(&record) {
        state.emit_remote_event(BROWSER_HANDOFF_CHANGED_EVENT, payload);
    }

    handoff_json_response(StatusCode::OK, &record)
}

/// `GET /api/v1/browser/{browserId}/handoff-status`
///
/// Returns the current browser handoff state for `browserId` (pending, completed, cancelled, or
/// idle if the tab exists without an active handoff).
pub async fn browser_handoff_status(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(browser_id): AxumPath<String>,
) -> Response {
    let device = match authenticate_browser_handoff_control(&state, &headers).await {
        Ok(device) => device,
        Err(response) => return response,
    };

    let browser_id = browser_id.trim().to_string();
    if browser_id.is_empty() {
        return handoff_error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMS",
            "browserId must be non-empty",
        );
    }

    let session = match lookup_authorized_session(&state, &device, &browser_id).await {
        Ok(session) => session,
        Err(response) => return response,
    };

    if let Some(mut record) = state.get_browser_handoff(&browser_id) {
        if session.is_none() && !is_machine_control(&device) {
            return handoff_error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "browser session not found in shared inventory",
            );
        }
        if let Some(session) = session {
            if session.title.is_some() {
                record.title = session.title;
            }
            if session.url.is_some() {
                record.url = session.url;
            }
        }
        return handoff_json_response(StatusCode::OK, &record);
    }

    let Some(session) = session else {
        return handoff_error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "browser session not found in shared inventory",
        );
    };

    let now = now_epoch_ms();
    let idle = BrowserHandoffRecord {
        request_id: String::new(),
        browser_id: session.browser_id,
        status: BrowserHandoffStatus::Idle,
        reason: None,
        title: session.title,
        url: session.url,
        agent_controlled: false,
        requested_at_ms: 0,
        updated_at_ms: now,
        resolved_by: None,
    };

    handoff_json_response(StatusCode::OK, &idle)
}

#[cfg(test)]
mod browser_handoff_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn setup_gateway_with_browser() -> (Arc<RemoteGatewayState>, String, String) {
        let state = Arc::new(RemoteGatewayState::new(
            Arc::new(crate::terminal::TerminalService::default()),
            crate::worktree::WorkspaceRegistry::new(),
        ));
        let backend = Arc::new(crate::remote::browser_backend::InProcessTestBackend::new());
        backend.sessions.lock().await.push(
            crate::remote::browser_backend::RemoteBrowserSessionSummary {
                browser_id: "tab-auth-1".into(),
                title: Some("Bank Login".into()),
                url: Some("https://bank.example.com/login".into()),
                visible: true,
            },
        );
        state.set_browser_backend(backend);
        let selection: RemoteActiveDesktopSelection = serde_json::from_value(serde_json::json!({
            "workspaceId": "ws-1",
            "worktreeSlug": "main",
            "updatedAtMs": 1
        }))
        .expect("active selection");
        state.set_active_selection(selection);

        let control_pin = state
            .auth_manager
            .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
            .expect("control grant");
        let (control_token, _) = state
            .auth_manager
            .exchange_pairing_code(&control_pin, "control-device")
            .expect("control token");
        let view_pin = state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::View);
        let (view_token, _) = state
            .auth_manager
            .exchange_pairing_code(&view_pin, "view-device")
            .expect("view token");

        (state, control_token, view_token)
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body bytes");
        serde_json::from_slice(&bytes).expect("valid json")
    }

    #[tokio::test]
    async fn browser_handoff_routes_enforce_auth_control_permission_and_no_store() {
        let (state, _control_token, view_token) = setup_gateway_with_browser().await;
        let app = create_remote_router(Arc::clone(&state));

        // 1. Missing bearer token -> 401 + Cache-Control: no-store on all 3 routes
        for (method, uri, body) in [
            (
                "POST",
                "/api/v1/browser/tab-auth-1/request-help",
                r#"{"reason":"2FA"}"#,
            ),
            ("POST", "/api/v1/browser/tab-auth-1/done-handoff", r#"{}"#),
            ("GET", "/api/v1/browser/tab-auth-1/handoff-status", ""),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::HOST, "127.0.0.1:43821")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{method} {uri} must set Cache-Control: no-store"
            );
        }

        // 2. View-only device -> 403 BROWSER_FORBIDDEN + Cache-Control: no-store on all 3 routes
        for (method, uri, body) in [
            (
                "POST",
                "/api/v1/browser/tab-auth-1/request-help",
                r#"{"reason":"2FA"}"#,
            ),
            ("POST", "/api/v1/browser/tab-auth-1/done-handoff", r#"{}"#),
            ("GET", "/api/v1/browser/tab-auth-1/handoff-status", ""),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::HOST, "127.0.0.1:43821")
                        .header(header::AUTHORIZATION, format!("Bearer {view_token}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{method} {uri} must set Cache-Control: no-store"
            );
            let json = response_json(resp).await;
            assert_eq!(json["error"]["code"], "BROWSER_FORBIDDEN");
        }
    }

    #[tokio::test]
    async fn browser_handoff_request_help_status_and_done_handoff_lifecycle() {
        let (state, control_token, _) = setup_gateway_with_browser().await;
        let app = create_remote_router(Arc::clone(&state));
        let mut events_rx = state.event_tx.subscribe();

        // 1. Trigger request-help
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/browser/tab-auth-1/request-help")
                    .header(header::HOST, "127.0.0.1:43821")
                    .header(header::AUTHORIZATION, format!("Bearer {control_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reason":"Complete 2FA login"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let created = response_json(resp).await;
        assert_eq!(created["browserId"], "tab-auth-1");
        assert_eq!(created["status"], "pending");
        assert_eq!(created["reason"], "Complete 2FA login");
        assert_eq!(created["title"], "Bank Login");
        assert_eq!(created["url"], "https://bank.example.com/login");
        assert_eq!(created["agentControlled"], false);

        // Verify remote event broadcast
        let ev_raw = events_rx.try_recv().expect("browserHandoffChanged event");
        let ev: serde_json::Value = serde_json::from_str(&ev_raw).unwrap();
        assert_eq!(ev["event"], BROWSER_HANDOFF_CHANGED_EVENT);
        assert_eq!(ev["payload"]["status"], "pending");
        assert_eq!(ev["payload"]["reason"], "Complete 2FA login");

        // 2. Poll handoff-status
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/browser/tab-auth-1/handoff-status")
                    .header(header::HOST, "127.0.0.1:43821")
                    .header(header::AUTHORIZATION, format!("Bearer {control_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let status_json = response_json(resp).await;
        assert_eq!(status_json["status"], "pending");
        assert_eq!(status_json["requestId"], created["requestId"]);

        // 3. Complete handoff -> agentControlled: true
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/browser/tab-auth-1/done-handoff")
                    .header(header::HOST, "127.0.0.1:43821")
                    .header(header::AUTHORIZATION, format!("Bearer {control_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"outcome":"complete"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let done_json = response_json(resp).await;
        assert_eq!(done_json["status"], "completed");
        assert_eq!(done_json["agentControlled"], true);

        let ev_done_raw = events_rx.try_recv().expect("done event");
        let ev_done: serde_json::Value = serde_json::from_str(&ev_done_raw).unwrap();
        assert_eq!(ev_done["event"], BROWSER_HANDOFF_CHANGED_EVENT);
        assert_eq!(ev_done["payload"]["status"], "completed");
        assert_eq!(ev_done["payload"]["agentControlled"], true);
    }

    #[tokio::test]
    async fn browser_handoff_cancel_revokes_lease_and_validation_errors_are_structured() {
        let (state, control_token, _) = setup_gateway_with_browser().await;
        let app = create_remote_router(Arc::clone(&state));

        // Empty reason -> 400 INVALID_PARAMS
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/browser/tab-auth-1/request-help")
                    .header(header::HOST, "127.0.0.1:43821")
                    .header(header::AUTHORIZATION, format!("Bearer {control_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reason":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let err = response_json(resp).await;
        assert_eq!(err["error"]["code"], "INVALID_PARAMS");

        // Unknown browserId -> 404 NOT_FOUND
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/browser/does-not-exist/request-help")
                    .header(header::HOST, "127.0.0.1:43821")
                    .header(header::AUTHORIZATION, format!("Bearer {control_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reason":"Approve payment"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let err = response_json(resp).await;
        assert_eq!(err["error"]["code"], "NOT_FOUND");

        // Cancel handoff -> agentControlled: false
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/browser/tab-auth-1/done-handoff")
                    .header(header::HOST, "127.0.0.1:43821")
                    .header(header::AUTHORIZATION, format!("Bearer {control_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"outcome":"cancel"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cancelled = response_json(resp).await;
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["agentControlled"], false);
    }

    #[tokio::test]
    async fn browser_handoff_capability_advertised_for_control_devices_only() {
        let caps_control = gateway_capability_names(true, true, true, true, true, false);
        assert!(caps_control.contains(&BROWSER_HANDOFF_CAPABILITY));
        let caps_view = gateway_capability_names(true, true, false, true, true, false);
        assert!(!caps_view.contains(&BROWSER_HANDOFF_CAPABILITY));
    }
}
