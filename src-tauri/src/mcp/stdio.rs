use crate::mcp::config::{load_config, resolve_default_mcp_config_path, McpConfig};
use crate::mcp::protocol::{
    JsonRpcRequest, JsonRpcResponse, PARSE_ERROR, SERVER_DISABLED_ERROR, SERVER_UNAVAILABLE_ERROR,
};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::time::Duration;

const MAX_STDIO_LINE_BYTES: usize = 4 * 1024 * 1024;

enum BoundedLine {
    Eof,
    Line,
    TooLong,
}

fn read_bounded_line(
    reader: &mut dyn BufRead,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let read = reader.take((max_bytes + 1) as u64).read_until(b'\n', buf)?;
    if read == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_bytes {
        if buf.last() != Some(&b'\n') {
            loop {
                let available = reader.fill_buf()?;
                if available.is_empty() {
                    break;
                }
                if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = available.len();
                reader.consume(len);
            }
        }
        buf.clear();
        return Ok(BoundedLine::TooLong);
    }
    Ok(BoundedLine::Line)
}

fn write_json_line(out: &mut dyn Write, value: &JsonRpcResponse) -> Result<(), String> {
    let line = serde_json::to_string(value)
        .map_err(|err| format!("failed to serialize JSON-RPC response: {err}"))?;
    writeln!(out, "{line}").map_err(|err| format!("failed to write stdout: {err}"))?;
    out.flush()
        .map_err(|err| format!("failed to flush stdout: {err}"))
}

fn error_response_for_config(id: Value, code: i64, message: &str) -> JsonRpcResponse {
    JsonRpcResponse::err(
        id,
        code,
        message.to_string(),
        Some(json!({ "source": "ferryx-mcp-stdio-bridge" })),
    )
}

fn send_bridge_request(
    runtime: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    endpoint: &str,
    bearer_token: &str,
    payload: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    runtime.block_on(async {
        client
            .post(endpoint)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {bearer_token}"),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("x-ferryx-mcp-client", "ferryx-mcp-stdio")
            .body(payload.to_string())
            .send()
            .await
    })
}

/// Process newline-delimited JSON-RPC from `reader` and write responses to `writer`.
///
/// Extracted so unit/integration tests can exercise the exact stdio bridge protocol cleanly
/// without spawning an external GUI process.
pub fn run_stdio_bridge_with_io(
    config: &McpConfig,
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
) -> i32 {
    run_stdio_bridge_with_io_and_path(config, None, reader, writer)
}

fn run_stdio_bridge_with_io_and_path(
    config: &McpConfig,
    config_path: Option<&Path>,
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = write_json_line(
                writer,
                &error_response_for_config(
                    Value::Null,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!("MCP_BRIDGE_RUNTIME_ERROR: {err}"),
                ),
            );
            return 1;
        }
    };

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            let _ = write_json_line(
                writer,
                &error_response_for_config(
                    Value::Null,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!("MCP_BRIDGE_HTTP_ERROR: {err}"),
                ),
            );
            return 1;
        }
    };

    let mut current_config = config.clone();
    let mut endpoint = format!("http://127.0.0.1:{}/mcp", current_config.port);
    let mut raw_line = Vec::new();
    let mut saw_any_line = false;

    loop {
        match read_bounded_line(reader, &mut raw_line, MAX_STDIO_LINE_BYTES) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::TooLong) => {
                saw_any_line = true;
                let _ = write_json_line(
                    writer,
                    &error_response_for_config(
                        Value::Null,
                        PARSE_ERROR,
                        &format!(
                            "JSON-RPC request line exceeds maximum allowed size of {MAX_STDIO_LINE_BYTES} bytes"
                        ),
                    ),
                );
                continue;
            }
            Ok(BoundedLine::Line) => {}
            Err(err) => {
                let _ = write_json_line(
                    writer,
                    &error_response_for_config(
                        Value::Null,
                        SERVER_UNAVAILABLE_ERROR,
                        &format!("MCP_BRIDGE_STDIN_ERROR: {err}"),
                    ),
                );
                return 1;
            }
        }

        let line = match std::str::from_utf8(&raw_line) {
            Ok(s) => s,
            Err(_) => {
                saw_any_line = true;
                let _ = write_json_line(
                    writer,
                    &error_response_for_config(
                        Value::Null,
                        PARSE_ERROR,
                        "malformed UTF-8 JSON-RPC input on stdin",
                    ),
                );
                continue;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_any_line = true;

        let parsed_req = serde_json::from_str::<JsonRpcRequest>(trimmed).ok();
        let is_notification = parsed_req.as_ref().is_some_and(|r| r.id.is_none());
        let req_id = parsed_req.and_then(|r| r.id).unwrap_or(Value::Null);

        if !current_config.enabled || current_config.bearer_token.trim().is_empty() {
            if is_notification {
                continue;
            }
            let _ = write_json_line(
                writer,
                &error_response_for_config(
                    req_id,
                    SERVER_DISABLED_ERROR,
                    "MCP_DISABLED: Ferryx built-in MCP server is disabled. Enable it in Settings → MCP Server.",
                ),
            );
            continue;
        }

        if serde_json::from_str::<Value>(trimmed).is_err() {
            let _ = write_json_line(
                writer,
                &error_response_for_config(
                    Value::Null,
                    PARSE_ERROR,
                    "malformed JSON-RPC input on stdin",
                ),
            );
            continue;
        }

        let mut response = send_bridge_request(
            &runtime,
            &client,
            &endpoint,
            &current_config.bearer_token,
            trimmed,
        );

        let should_retry = match &response {
            Ok(resp) => resp.status() == reqwest::StatusCode::UNAUTHORIZED,
            Err(_) => true,
        };
        if should_retry {
            if let Some(path) = config_path {
                if let Ok(reloaded) = load_config(path) {
                    current_config = reloaded;
                    endpoint = format!("http://127.0.0.1:{}/mcp", current_config.port);
                    if current_config.enabled && !current_config.bearer_token.trim().is_empty() {
                        response = send_bridge_request(
                            &runtime,
                            &client,
                            &endpoint,
                            &current_config.bearer_token,
                            trimmed,
                        );
                    }
                }
            }
        }

        match response {
            Ok(resp) if resp.status().as_u16() == 202 => {
                // Notification accepted (no JSON-RPC response line required).
            }
            Ok(resp) => {
                if is_notification {
                    continue;
                }
                let status = resp.status();
                let body = runtime.block_on(resp.text()).unwrap_or_default();
                if let Ok(parsed) = serde_json::from_str::<JsonRpcResponse>(&body) {
                    let _ = write_json_line(writer, &parsed);
                } else {
                    let _ = write_json_line(
                        writer,
                        &error_response_for_config(
                            req_id,
                            SERVER_UNAVAILABLE_ERROR,
                            &format!("MCP_HTTP_ERROR ({status}): {body}"),
                        ),
                    );
                }
            }
            Err(err) => {
                if is_notification {
                    continue;
                }
                let _ = write_json_line(
                    writer,
                    &error_response_for_config(
                        req_id,
                        SERVER_UNAVAILABLE_ERROR,
                        &format!("MCP_UNAVAILABLE: Ferryx desktop MCP server unreachable at {endpoint}: {err}"),
                    ),
                );
            }
        }
    }

    if !saw_any_line && (!current_config.enabled || current_config.bearer_token.trim().is_empty()) {
        let _ = write_json_line(
            writer,
            &error_response_for_config(
                Value::Null,
                SERVER_DISABLED_ERROR,
                "MCP_DISABLED: Ferryx built-in MCP server is disabled. Enable it in Settings → MCP Server.",
            ),
        );
        return 2;
    }

    0
}

pub fn run_mcp_stdio_from_path(config_path: &Path) -> i32 {
    let config = match load_config(config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let _ = write_json_line(
                &mut lock,
                &error_response_for_config(
                    Value::Null,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!("MCP_CONFIG_ERROR: {err}"),
                ),
            );
            return 1;
        }
    };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut in_lock = stdin.lock();
    let mut out_lock = stdout.lock();
    run_stdio_bridge_with_io_and_path(&config, Some(config_path), &mut in_lock, &mut out_lock)
}

pub fn run_mcp_stdio_cli(_args: &[String]) -> i32 {
    let config_path = match resolve_default_mcp_config_path() {
        Ok(path) => path,
        Err(err) => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let _ = write_json_line(
                &mut lock,
                &error_response_for_config(
                    Value::Null,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!("MCP_CONFIG_PATH_ERROR: {err}"),
                ),
            );
            return 1;
        }
    };
    run_mcp_stdio_from_path(&config_path)
}
