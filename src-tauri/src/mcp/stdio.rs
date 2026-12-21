use crate::mcp::config::{load_config, resolve_default_mcp_config_path, McpConfig};
use crate::mcp::protocol::{
    JsonRpcRequest, JsonRpcResponse, PARSE_ERROR, SERVER_DISABLED_ERROR, SERVER_UNAVAILABLE_ERROR,
};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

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

/// Process newline-delimited JSON-RPC from `reader` and write responses to `writer`.
///
/// Extracted so unit/integration tests can exercise the exact stdio bridge protocol cleanly
/// without spawning an external GUI process.
pub fn run_stdio_bridge_with_io(
    config: &McpConfig,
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

    let endpoint = format!("http://127.0.0.1:{}/mcp", config.port);
    let mut line = String::new();
    let mut saw_any_line = false;

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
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

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_any_line = true;

        let req_id = serde_json::from_str::<JsonRpcRequest>(trimmed)
            .ok()
            .and_then(|r| r.id)
            .unwrap_or(Value::Null);

        if !config.enabled || config.bearer_token.trim().is_empty() {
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

        let response = runtime.block_on(async {
            client
                .post(&endpoint)
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", config.bearer_token),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("x-ferryx-mcp-client", "ferryx-mcp-stdio")
                .body(trimmed.to_string())
                .send()
                .await
        });

        match response {
            Ok(resp) if resp.status().as_u16() == 202 => {
                // Notification accepted (no JSON-RPC response line required).
            }
            Ok(resp) => {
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

    if !saw_any_line && (!config.enabled || config.bearer_token.trim().is_empty()) {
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
    run_stdio_bridge_with_io(&config, &mut in_lock, &mut out_lock)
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
