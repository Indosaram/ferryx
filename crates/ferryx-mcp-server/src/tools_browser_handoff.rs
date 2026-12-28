//! Browser handoff tools for the general MCP server (`ferryx-mcp-server`).
//!
//! Exposes:
//! - `ferryx_browser_request_help` (`browserId`, `reason`)
//! - `ferryx_browser_handoff_status` (`browserId`)
//!
//! Also provides [`BrowserHandoffGatewayClient`] for talking to the daemon / remote gateway's
//! dedicated `browserHandoffV1` HTTP routes with capability gating (`CAPABILITY_UNSUPPORTED` on
//! older paired hosts).

#![allow(clippy::result_large_err)]

use crate::protocol::McpToolDefinition;
use crate::tools::McpToolError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Capability token advertised by remote gateways that implement the dedicated browser handoff
/// routes (`POST /api/v1/browser/{id}/request-help`, `POST /api/v1/browser/{id}/done-handoff`,
/// `GET /api/v1/browser/{id}/handoff-status`).
pub const BROWSER_HANDOFF_CAPABILITY: &str = "browserHandoffV1";

/// Structured error code returned when targeting a paired host whose `/api/v1/capabilities`
/// response does not advertise [`BROWSER_HANDOFF_CAPABILITY`].
pub const CAPABILITY_UNSUPPORTED_CODE: &str = "CAPABILITY_UNSUPPORTED";

pub const TOOL_BROWSER_REQUEST_HELP: &str = "ferryx_browser_request_help";
pub const TOOL_BROWSER_HANDOFF_STATUS: &str = "ferryx_browser_handoff_status";

const MAX_REASON_BYTES: usize = 512;

/// Tool definitions appended into [`crate::tools::tool_definitions`].
pub fn browser_handoff_tool_definitions() -> Vec<McpToolDefinition> {
    vec![
        McpToolDefinition {
            name: TOOL_BROWSER_REQUEST_HELP.to_string(),
            description: "Request human handoff on an embedded browser tab (for 2FA, CAPTCHA, login, or approval). Releases agent control until the user completes or cancels the handoff on desktop or mobile.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "browserId": {
                        "type": "string",
                        "description": "Target embedded browser tab ID."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Short human-readable explanation of what the user needs to do (e.g. 'Complete 2FA login')."
                    }
                },
                "required": ["browserId", "reason"]
            }),
        },
        McpToolDefinition {
            name: TOOL_BROWSER_HANDOFF_STATUS.to_string(),
            description: "Query the current human handoff status (idle, pending, completed, or cancelled) for an embedded browser tab.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "browserId": {
                        "type": "string",
                        "description": "Target embedded browser tab ID."
                    }
                },
                "required": ["browserId"]
            }),
        },
    ]
}

fn require_non_empty<'a>(args: &'a Value, key: &str) -> Result<&'a str, McpToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            McpToolError::invalid_params(
                "INVALID_PARAMS",
                format!("missing or empty required string argument `{key}`"),
            )
        })
}

/// Validates arguments for `ferryx_browser_request_help` and `ferryx_browser_handoff_status`.
/// Returns `None` if `name` is not a browser handoff tool.
pub fn validate_browser_handoff_tool(name: &str, args: &Value) -> Option<Result<(), McpToolError>> {
    match name {
        TOOL_BROWSER_REQUEST_HELP => Some(
            require_non_empty(args, "browserId").and_then(|_| {
                let reason = require_non_empty(args, "reason")?;
                if reason.len() > MAX_REASON_BYTES {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        format!("`reason` exceeds maximum length of {MAX_REASON_BYTES} bytes"),
                    ));
                }
                Ok(())
            }),
        ),
        TOOL_BROWSER_HANDOFF_STATUS => Some(require_non_empty(args, "browserId").map(|_| ())),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserHandoffRecordDto {
    #[serde(default)]
    pub request_id: String,
    pub browser_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub agent_controlled: bool,
    #[serde(default)]
    pub requested_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
}

/// HTTP client for calling a remote gateway's `browserHandoffV1` routes with bearer auth and
/// explicit capability negotiation.
#[derive(Clone)]
pub struct BrowserHandoffGatewayClient {
    base_url: String,
    bearer_token: String,
    http: reqwest::Client,
}

impl BrowserHandoffGatewayClient {
    pub fn new(base_url: impl Into<String>, bearer_token: impl Into<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        Self {
            base_url,
            bearer_token: bearer_token.into(),
            http: reqwest::Client::new(),
        }
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.bearer_token)
    }

    /// Verifies that the paired host advertises [`BROWSER_HANDOFF_CAPABILITY`] on
    /// `GET /api/v1/capabilities`. Returns `CAPABILITY_UNSUPPORTED` on older hosts.
    pub async fn ensure_supported(&self) -> Result<(), McpToolError> {
        let url = format!("{}/api/v1/capabilities", self.base_url);
        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .send()
            .await
            .map_err(|err| {
                McpToolError::internal(
                    "GATEWAY_UNREACHABLE",
                    format!("failed to query host capabilities: {err}"),
                )
            })?;

        if !resp.status().is_success() {
            return Err(map_gateway_error(resp).await);
        }

        let payload: Value = resp.json().await.map_err(|err| {
            McpToolError::internal(
                "INVALID_GATEWAY_RESPONSE",
                format!("invalid capabilities JSON: {err}"),
            )
        })?;

        let supported = payload
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|caps| {
                caps.iter()
                    .any(|entry| entry.as_str() == Some(BROWSER_HANDOFF_CAPABILITY))
            });

        if !supported {
            return Err(McpToolError::internal(
                CAPABILITY_UNSUPPORTED_CODE,
                format!(
                    "paired host does not advertise `{BROWSER_HANDOFF_CAPABILITY}` capability; update the host to use browser handoff"
                ),
            ));
        }
        Ok(())
    }

    pub async fn request_help(
        &self,
        browser_id: &str,
        reason: &str,
    ) -> Result<BrowserHandoffRecordDto, McpToolError> {
        let browser_id = browser_id.trim();
        let reason = reason.trim();
        if browser_id.is_empty() {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "missing or empty required string argument `browserId`",
            ));
        }
        if reason.is_empty() {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "missing or empty required string argument `reason`",
            ));
        }
        if reason.len() > MAX_REASON_BYTES {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                format!("`reason` exceeds maximum length of {MAX_REASON_BYTES} bytes"),
            ));
        }

        self.ensure_supported().await?;

        let url = format!(
            "{}/api/v1/browser/{}/request-help",
            self.base_url,
            url_encode_segment(browser_id)
        );
        let resp = self
            .http
            .post(&url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .json(&json!({ "reason": reason }))
            .send()
            .await
            .map_err(|err| {
                McpToolError::internal(
                    "GATEWAY_UNREACHABLE",
                    format!("request-help call failed: {err}"),
                )
            })?;

        if !resp.status().is_success() {
            return Err(map_gateway_error(resp).await);
        }

        resp.json::<BrowserHandoffRecordDto>().await.map_err(|err| {
            McpToolError::internal(
                "INVALID_GATEWAY_RESPONSE",
                format!("invalid request-help response JSON: {err}"),
            )
        })
    }

    pub async fn handoff_status(
        &self,
        browser_id: &str,
    ) -> Result<BrowserHandoffRecordDto, McpToolError> {
        let browser_id = browser_id.trim();
        if browser_id.is_empty() {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "missing or empty required string argument `browserId`",
            ));
        }

        self.ensure_supported().await?;

        let url = format!(
            "{}/api/v1/browser/{}/handoff-status",
            self.base_url,
            url_encode_segment(browser_id)
        );
        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .send()
            .await
            .map_err(|err| {
                McpToolError::internal(
                    "GATEWAY_UNREACHABLE",
                    format!("handoff-status call failed: {err}"),
                )
            })?;

        if !resp.status().is_success() {
            return Err(map_gateway_error(resp).await);
        }

        resp.json::<BrowserHandoffRecordDto>().await.map_err(|err| {
            McpToolError::internal(
                "INVALID_GATEWAY_RESPONSE",
                format!("invalid handoff-status response JSON: {err}"),
            )
        })
    }

    pub async fn done_handoff(
        &self,
        browser_id: &str,
        outcome: &str,
    ) -> Result<BrowserHandoffRecordDto, McpToolError> {
        let browser_id = browser_id.trim();
        if browser_id.is_empty() {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "missing or empty required string argument `browserId`",
            ));
        }

        self.ensure_supported().await?;

        let url = format!(
            "{}/api/v1/browser/{}/done-handoff",
            self.base_url,
            url_encode_segment(browser_id)
        );
        let resp = self
            .http
            .post(&url)
            .header(reqwest::header::AUTHORIZATION, self.auth_header())
            .json(&json!({ "outcome": outcome }))
            .send()
            .await
            .map_err(|err| {
                McpToolError::internal(
                    "GATEWAY_UNREACHABLE",
                    format!("done-handoff call failed: {err}"),
                )
            })?;

        if !resp.status().is_success() {
            return Err(map_gateway_error(resp).await);
        }

        resp.json::<BrowserHandoffRecordDto>().await.map_err(|err| {
            McpToolError::internal(
                "INVALID_GATEWAY_RESPONSE",
                format!("invalid done-handoff response JSON: {err}"),
            )
        })
    }
}

fn url_encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn map_gateway_error(resp: reqwest::Response) -> McpToolError {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if let Ok(parsed) = serde_json::from_str::<Value>(&body) {
        if let Some(err_obj) = parsed.get("error").and_then(Value::as_object) {
            let code = err_obj
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("GATEWAY_ERROR");
            let message = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("browser handoff request failed");
            return if status == reqwest::StatusCode::BAD_REQUEST {
                McpToolError::invalid_params(code, message)
            } else {
                McpToolError::internal(code, message)
            };
        }
    }
    let fallback_code = match status {
        reqwest::StatusCode::BAD_REQUEST => "INVALID_PARAMS",
        reqwest::StatusCode::UNAUTHORIZED => "UNAUTHORIZED",
        reqwest::StatusCode::FORBIDDEN => "BROWSER_FORBIDDEN",
        reqwest::StatusCode::NOT_FOUND => "NOT_FOUND",
        _ => "GATEWAY_ERROR",
    };
    let message = if body.trim().is_empty() {
        format!("gateway returned HTTP {}", status.as_u16())
    } else {
        body
    };
    if status == reqwest::StatusCode::BAD_REQUEST {
        McpToolError::invalid_params(fallback_code, message)
    } else {
        McpToolError::internal(fallback_code, message)
    }
}

#[cfg(test)]
mod browser_handoff_tests {
    use super::*;
    use crate::tools::{dispatch_tool_call, tool_definitions, UnavailableMcpBackend};
    use axum::extract::{Path, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[derive(Clone)]
    struct MockGatewayState {
        token: String,
        advertise_capability: bool,
        tabs: Arc<Vec<String>>,
        handoffs: Arc<Mutex<HashMap<String, BrowserHandoffRecordDto>>>,
    }

    fn no_store_json(status: StatusCode, body: Value) -> Response {
        (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
    }

    fn check_auth(state: &MockGatewayState, headers: &HeaderMap) -> Result<(), Response> {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth != format!("Bearer {}", state.token) {
            return Err(no_store_json(
                StatusCode::UNAUTHORIZED,
                json!({ "error": { "code": "UNAUTHORIZED", "message": "unauthorized" } }),
            ));
        }
        Ok(())
    }

    async fn mock_capabilities(
        State(state): State<MockGatewayState>,
        headers: HeaderMap,
    ) -> Response {
        if let Err(resp) = check_auth(&state, &headers) {
            return resp;
        }
        let mut caps = vec!["browserRemoteV1"];
        if state.advertise_capability {
            caps.push(BROWSER_HANDOFF_CAPABILITY);
        }
        no_store_json(StatusCode::OK, json!({ "capabilities": caps }))
    }

    async fn mock_request_help(
        State(state): State<MockGatewayState>,
        headers: HeaderMap,
        Path(browser_id): Path<String>,
        Json(body): Json<Value>,
    ) -> Response {
        if let Err(resp) = check_auth(&state, &headers) {
            return resp;
        }
        if !state.tabs.iter().any(|t| t == &browser_id) {
            return no_store_json(
                StatusCode::NOT_FOUND,
                json!({ "error": { "code": "NOT_FOUND", "message": "browser tab not found" } }),
            );
        }
        let reason = body
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if reason.is_empty() {
            return no_store_json(
                StatusCode::BAD_REQUEST,
                json!({ "error": { "code": "INVALID_PARAMS", "message": "reason is required" } }),
            );
        }
        let record = BrowserHandoffRecordDto {
            request_id: "handoff_mock_1".into(),
            browser_id: browser_id.clone(),
            status: "pending".into(),
            reason: Some(reason.to_string()),
            title: Some("Auth Portal".into()),
            url: Some("https://auth.example.com".into()),
            agent_controlled: false,
            requested_at_ms: 1000,
            updated_at_ms: 1000,
            resolved_by: None,
        };
        state.handoffs.lock().insert(browser_id, record.clone());
        no_store_json(StatusCode::OK, serde_json::to_value(record).unwrap())
    }

    async fn mock_handoff_status(
        State(state): State<MockGatewayState>,
        headers: HeaderMap,
        Path(browser_id): Path<String>,
    ) -> Response {
        if let Err(resp) = check_auth(&state, &headers) {
            return resp;
        }
        if !state.tabs.iter().any(|t| t == &browser_id) {
            return no_store_json(
                StatusCode::NOT_FOUND,
                json!({ "error": { "code": "NOT_FOUND", "message": "browser tab not found" } }),
            );
        }
        let record = state
            .handoffs
            .lock()
            .get(&browser_id)
            .cloned()
            .unwrap_or_else(|| BrowserHandoffRecordDto {
                request_id: String::new(),
                browser_id,
                status: "idle".into(),
                reason: None,
                title: Some("Auth Portal".into()),
                url: Some("https://auth.example.com".into()),
                agent_controlled: false,
                requested_at_ms: 0,
                updated_at_ms: 1000,
                resolved_by: None,
            });
        no_store_json(StatusCode::OK, serde_json::to_value(record).unwrap())
    }

    async fn mock_done_handoff(
        State(state): State<MockGatewayState>,
        headers: HeaderMap,
        Path(browser_id): Path<String>,
        Json(body): Json<Value>,
    ) -> Response {
        if let Err(resp) = check_auth(&state, &headers) {
            return resp;
        }
        let outcome = body
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("complete");
        let cancel = outcome == "cancel";
        let record = BrowserHandoffRecordDto {
            request_id: "handoff_mock_1".into(),
            browser_id: browser_id.clone(),
            status: if cancel { "cancelled" } else { "completed" }.into(),
            reason: Some("Complete 2FA".into()),
            title: Some("Auth Portal".into()),
            url: Some("https://auth.example.com".into()),
            agent_controlled: !cancel,
            requested_at_ms: 1000,
            updated_at_ms: 2000,
            resolved_by: Some("mobile-control".into()),
        };
        state.handoffs.lock().insert(browser_id, record.clone());
        no_store_json(StatusCode::OK, serde_json::to_value(record).unwrap())
    }

    async fn spawn_mock_gateway(advertise_capability: bool) -> String {
        let state = MockGatewayState {
            token: "test-control-token".into(),
            advertise_capability,
            tabs: Arc::new(vec!["tab-1".into()]),
            handoffs: Arc::new(Mutex::new(HashMap::new())),
        };
        let app = Router::new()
            .route("/api/v1/capabilities", get(mock_capabilities))
            .route(
                "/api/v1/browser/{browserId}/request-help",
                post(mock_request_help),
            )
            .route(
                "/api/v1/browser/{browserId}/handoff-status",
                get(mock_handoff_status),
            )
            .route(
                "/api/v1/browser/{browserId}/done-handoff",
                post(mock_done_handoff),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock gateway");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[test]
    fn browser_handoff_tools_registered_in_mcp_definitions() {
        let defs = tool_definitions();
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&TOOL_BROWSER_REQUEST_HELP));
        assert!(names.contains(&TOOL_BROWSER_HANDOFF_STATUS));
    }

    #[tokio::test]
    async fn browser_handoff_mcp_validation_rejects_empty_args() {
        let err = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_BROWSER_REQUEST_HELP,
            json!({ "browserId": "tab-1", "reason": "   " }),
        )
        .await
        .expect_err("empty reason must fail");
        assert_eq!(err.error_code, "INVALID_PARAMS");

        let err = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_BROWSER_REQUEST_HELP,
            json!({ "browserId": "", "reason": "2FA" }),
        )
        .await
        .expect_err("empty browserId must fail");
        assert_eq!(err.error_code, "INVALID_PARAMS");

        let err = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_BROWSER_HANDOFF_STATUS,
            json!({}),
        )
        .await
        .expect_err("missing browserId must fail");
        assert_eq!(err.error_code, "INVALID_PARAMS");

        // Valid args pass validation and reach backend
        let err = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_BROWSER_REQUEST_HELP,
            json!({ "browserId": "tab-1", "reason": "Complete 2FA" }),
        )
        .await
        .expect_err("unavailable backend");
        assert_eq!(err.error_code, "BACKEND_UNAVAILABLE");
    }

    #[tokio::test]
    async fn browser_handoff_gateway_client_full_lifecycle_and_errors() {
        let base_url = spawn_mock_gateway(true).await;
        let client = BrowserHandoffGatewayClient::new(&base_url, "test-control-token");

        // Unknown tab -> NOT_FOUND
        let not_found = client
            .request_help("missing-tab", "Complete 2FA")
            .await
            .expect_err("unknown tab must fail");
        assert_eq!(not_found.error_code, "NOT_FOUND");

        // Request help -> pending
        let pending = client
            .request_help("tab-1", "Complete 2FA")
            .await
            .expect("request_help succeeds");
        assert_eq!(pending.status, "pending");
        assert_eq!(pending.reason.as_deref(), Some("Complete 2FA"));
        assert!(!pending.agent_controlled);

        // Status -> pending
        let status = client
            .handoff_status("tab-1")
            .await
            .expect("handoff_status succeeds");
        assert_eq!(status.status, "pending");
        assert_eq!(status.request_id, pending.request_id);

        // Done handoff (complete) -> agentControlled: true
        let completed = client
            .done_handoff("tab-1", "complete")
            .await
            .expect("done_handoff complete");
        assert_eq!(completed.status, "completed");
        assert!(completed.agent_controlled);

        // Done handoff (cancel) -> agentControlled: false
        let cancelled = client
            .done_handoff("tab-1", "cancel")
            .await
            .expect("done_handoff cancel");
        assert_eq!(cancelled.status, "cancelled");
        assert!(!cancelled.agent_controlled);
    }

    #[tokio::test]
    async fn browser_handoff_gateway_client_returns_capability_unsupported_on_older_host() {
        let base_url = spawn_mock_gateway(false).await;
        let client = BrowserHandoffGatewayClient::new(&base_url, "test-control-token");

        let err = client
            .request_help("tab-1", "Complete 2FA")
            .await
            .expect_err("older host without browserHandoffV1 must return CAPABILITY_UNSUPPORTED");
        assert_eq!(err.error_code, CAPABILITY_UNSUPPORTED_CODE);

        let err = client
            .handoff_status("tab-1")
            .await
            .expect_err("older host handoff_status must return CAPABILITY_UNSUPPORTED");
        assert_eq!(err.error_code, CAPABILITY_UNSUPPORTED_CODE);
    }
}
