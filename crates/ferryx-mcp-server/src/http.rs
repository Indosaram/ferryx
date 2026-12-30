use crate::audit::{McpAuditEntry, McpAuditLog, McpAuditOutcome};
use crate::config::constant_time_eq;
use crate::protocol::{
    initialize_result, validate_request, JsonRpcRequest, JsonRpcResponse, INVALID_PARAMS,
    MCP_PROTOCOL_VERSION, METHOD_NOT_FOUND, PARSE_ERROR,
};
use crate::tools::{dispatch_tool_call, tool_definitions, McpBackend};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

fn cached_tools_list() -> &'static Value {
    static TOOLS_LIST: OnceLock<Value> = OnceLock::new();
    TOOLS_LIST.get_or_init(|| json!({ "tools": tool_definitions() }))
}

#[derive(Clone)]
struct HttpState {
    bearer_token: Arc<RwLock<String>>,
    backend: Arc<dyn McpBackend>,
    audit: McpAuditLog,
}

pub struct McpHttpServer {
    pub active_port: u16,
    pub endpoint_url: String,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl McpHttpServer {
    /// Start the loopback-only (`127.0.0.1`) Streamable HTTP MCP server.
    ///
    /// NEVER binds to `0.0.0.0` or any non-loopback address. If `preferred_port` is already in
    /// use, falls back to an ephemeral loopback port (`127.0.0.1:0`) and records the active port.
    pub async fn start(
        preferred_port: u16,
        bearer_token: Arc<RwLock<String>>,
        backend: Arc<dyn McpBackend>,
        audit: McpAuditLog,
    ) -> Result<Self, String> {
        let primary_addr = SocketAddr::from(([127, 0, 0, 1], preferred_port));
        let listener = match TcpListener::bind(primary_addr).await {
            Ok(listener) => listener,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && preferred_port != 0 => {
                let fallback = SocketAddr::from(([127, 0, 0, 1], 0));
                TcpListener::bind(fallback).await.map_err(|fallback_err| {
                    format!("failed to bind fallback loopback MCP listener: {fallback_err}")
                })?
            }
            Err(err) => {
                return Err(format!(
                    "failed to bind loopback MCP listener on {primary_addr}: {err}"
                ));
            }
        };

        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to read MCP listener address: {err}"))?;
        debug_assert!(local_addr.ip().is_loopback());
        let active_port = local_addr.port();
        let endpoint_url = format!("http://127.0.0.1:{active_port}/mcp");

        let state = HttpState {
            bearer_token,
            backend,
            audit,
        };
        let app = Router::new()
            .route("/mcp", post(handle_mcp_post))
            .route("/mcp/health", get(handle_health))
            .with_state(state);

        let cancel = CancellationToken::new();
        let shutdown_signal = cancel.clone();
        let task = ferryx_foundation::task::spawn(async move {
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                shutdown_signal.cancelled().await;
            });
            let _ = server.await;
        });

        Ok(Self {
            active_port,
            endpoint_url,
            cancel,
            task: Some(task),
        })
    }

    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
    }
}

impl Drop for McpHttpServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Returns true only for loopback `Host` header values (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_host(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        match rest.split_once(']') {
            Some((ipv6, port_part)) => {
                if !port_part.is_empty()
                    && !port_part
                        .strip_prefix(':')
                        .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                {
                    return false;
                }
                ipv6
            }
            None => return false,
        }
    } else if let Some((h, p)) = trimmed.rsplit_once(':') {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        trimmed
    };

    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// Returns true only for loopback `Origin` headers.
pub fn is_loopback_origin(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return false;
    }
    match parsed.host_str() {
        Some(host) => {
            host.eq_ignore_ascii_case("localhost")
                || host == "127.0.0.1"
                || host == "[::1]"
                || host == "::1"
        }
        None => false,
    }
}

fn check_loopback_headers(headers: &HeaderMap) -> Result<(), Response> {
    if let Some(host_value) = headers.get(header::HOST) {
        let host = host_value.to_str().unwrap_or("");
        if !is_loopback_host(host) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "FORBIDDEN_HOST", "message": "non-loopback Host rejected" })),
            )
                .into_response());
        }
    }
    if let Some(origin_value) = headers.get(header::ORIGIN) {
        let origin = origin_value.to_str().unwrap_or("");
        if !is_loopback_origin(origin) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "FORBIDDEN_ORIGIN", "message": "non-loopback Origin rejected" })),
            )
                .into_response());
        }
    }
    Ok(())
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = auth.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

async fn handle_health(headers: HeaderMap) -> Response {
    if let Err(resp) = check_loopback_headers(&headers) {
        return resp;
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "protocolVersion": MCP_PROTOCOL_VERSION
        })),
    )
        .into_response()
}

fn sanitize_client_name(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| !c.is_ascii_control())
        .take(64)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "mcp-http".to_string()
    } else {
        trimmed.to_string()
    }
}

async fn handle_mcp_post(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_loopback_headers(&headers) {
        return resp;
    }

    let expected_token = state.bearer_token.read().clone();
    let supplied = extract_bearer(&headers).unwrap_or("");
    if expected_token.is_empty()
        || !constant_time_eq(supplied.as_bytes(), expected_token.as_bytes())
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "UNAUTHORIZED",
                "message": "missing or invalid Bearer token"
            })),
        )
            .into_response();
    }

    let client_name = sanitize_client_name(
        headers
            .get("x-ferryx-mcp-client")
            .and_then(|v| v.to_str().ok()),
    );

    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            let resp = JsonRpcResponse::err(
                Value::Null,
                PARSE_ERROR,
                format!("malformed JSON-RPC payload: {err}"),
                None,
            );
            return (StatusCode::BAD_REQUEST, Json(resp)).into_response();
        }
    };

    let req_id = req.id.clone().unwrap_or(Value::Null);
    if let Err(err) = validate_request(&req) {
        let resp = JsonRpcResponse::err(req_id, err.code, err.message, err.data);
        return (StatusCode::BAD_REQUEST, Json(resp)).into_response();
    }

    if req.id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    match req.method.as_str() {
        "initialize" => {
            let result = initialize_result(env!("CARGO_PKG_VERSION"));
            (StatusCode::OK, Json(JsonRpcResponse::ok(req_id, result))).into_response()
        }
        "ping" => (StatusCode::OK, Json(JsonRpcResponse::ok(req_id, json!({})))).into_response(),
        "tools/list" => {
            let result = cached_tools_list().clone();
            (StatusCode::OK, Json(JsonRpcResponse::ok(req_id, result))).into_response()
        }
        "tools/call" => {
            let params = req.params.unwrap_or_else(|| json!({}));
            let tool_name = match params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(name) => name.to_string(),
                None => {
                    let resp = JsonRpcResponse::err(
                        req_id,
                        INVALID_PARAMS,
                        "tools/call requires non-empty `params.name`",
                        None,
                    );
                    return (StatusCode::OK, Json(resp)).into_response();
                }
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let started = Instant::now();
            match dispatch_tool_call(state.backend.as_ref(), &tool_name, args.clone()).await {
                Ok(tool_result) => {
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let outcome = if tool_result.is_error {
                        McpAuditOutcome::Error
                    } else {
                        McpAuditOutcome::Success
                    };
                    state.audit.record(McpAuditEntry::new(
                        client_name,
                        tool_name,
                        &args,
                        outcome,
                        duration_ms,
                        None,
                    ));
                    let value = serde_json::to_value(tool_result).unwrap_or_else(|_| json!({}));
                    (StatusCode::OK, Json(JsonRpcResponse::ok(req_id, value))).into_response()
                }
                Err(tool_err) => {
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let outcome = if tool_err.rpc_code == INVALID_PARAMS {
                        McpAuditOutcome::Rejected
                    } else {
                        McpAuditOutcome::Error
                    };
                    state.audit.record(McpAuditEntry::new(
                        client_name,
                        tool_name,
                        &args,
                        outcome,
                        duration_ms,
                        Some(tool_err.error_code.clone()),
                    ));
                    let mut data = serde_json::Map::new();
                    data.insert("code".into(), json!(tool_err.error_code));
                    if let Some(Value::Object(extra)) = tool_err.details {
                        for (k, v) in extra {
                            if k != "code" {
                                data.insert(k, v);
                            }
                        }
                    }
                    let resp = JsonRpcResponse::err(
                        req_id,
                        tool_err.rpc_code,
                        tool_err.message,
                        Some(Value::Object(data)),
                    );
                    (StatusCode::OK, Json(resp)).into_response()
                }
            }
        }
        other => {
            let resp = JsonRpcResponse::err(
                req_id,
                METHOD_NOT_FOUND,
                format!("unknown JSON-RPC method `{other}`"),
                None,
            );
            (StatusCode::OK, Json(resp)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::UnavailableMcpBackend;

    #[test]
    fn sanitize_client_name_strips_controls_and_truncates() {
        assert_eq!(sanitize_client_name(None), "mcp-http");
        assert_eq!(sanitize_client_name(Some("  \r\n\t  ")), "mcp-http");
        assert_eq!(
            sanitize_client_name(Some("claude\x00\n\x1bcode")),
            "claudecode"
        );
        let long = "a".repeat(100);
        assert_eq!(sanitize_client_name(Some(&long)).len(), 64);
    }

    #[tokio::test]
    async fn notifications_cancelled_returns_accepted_empty_body() {
        let state = HttpState {
            bearer_token: Arc::new(RwLock::new("secret-token".to_string())),
            backend: Arc::new(UnavailableMcpBackend),
            audit: McpAuditLog::new(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:3847".parse().unwrap());
        headers.insert(
            header::AUTHORIZATION,
            "Bearer secret-token".parse().unwrap(),
        );
        let body = Bytes::from_static(
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        );
        let resp = handle_mcp_post(State(state), headers, body).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024)
            .await
            .expect("body bytes");
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn tools_list_returns_cached_static_schema_identically() {
        let state = HttpState {
            bearer_token: Arc::new(RwLock::new("secret-token".to_string())),
            backend: Arc::new(UnavailableMcpBackend),
            audit: McpAuditLog::new(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:3847".parse().unwrap());
        headers.insert(
            header::AUTHORIZATION,
            "Bearer secret-token".parse().unwrap(),
        );
        let body = Bytes::from_static(br#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#);
        let resp1 = handle_mcp_post(State(state.clone()), headers.clone(), body.clone()).await;
        assert_eq!(resp1.status(), StatusCode::OK);
        let bytes1 = axum::body::to_bytes(resp1.into_body(), 1024 * 1024)
            .await
            .expect("body1");
        let resp2 = handle_mcp_post(State(state), headers, body).await;
        assert_eq!(resp2.status(), StatusCode::OK);
        let bytes2 = axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
            .await
            .expect("body2");
        assert_eq!(bytes1, bytes2);
        let parsed: Value = serde_json::from_slice(&bytes1).expect("valid json");
        assert_eq!(parsed["result"], *cached_tools_list());
        assert_eq!(parsed["result"], json!({ "tools": tool_definitions() }));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_mcp_server_cached_tools_list() {
        let _ = cached_tools_list();
        let started = Instant::now();
        let mut count = 0usize;
        for _ in 0..5_000usize {
            let v = cached_tools_list();
            count += v["tools"].as_array().map_or(0, Vec::len);
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "10WH_BENCH mcp_server_tools_list_5000_calls elapsed_ms={elapsed_ms:.3} total_tools={count}"
        );
        assert!(count > 0);
    }
}
