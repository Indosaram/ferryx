use crate::mcp::config::{load_config, resolve_default_mcp_config_path, McpConfig};
use crate::mcp::protocol::{
    JsonRpcRequest, JsonRpcResponse, PARSE_ERROR, SERVER_DISABLED_ERROR, SERVER_UNAVAILABLE_ERROR,
};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::time::Duration;

const MAX_STDIO_LINE_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Outlasts the slowest tools: opening a terminal on an SSH host may take the daemon 420 s, and
/// a browser act waits up to 300 s for its postcondition.
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(600);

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

fn accepts_requests(config: &McpConfig) -> bool {
    config.enabled && !config.bearer_token.trim().is_empty()
}

fn mcp_endpoint(config: &McpConfig) -> String {
    format!("http://127.0.0.1:{}/mcp", config.port)
}

fn outcome_unknown_response(id: Value, err: &reqwest::Error) -> JsonRpcResponse {
    error_response_for_config(
        id,
        SERVER_UNAVAILABLE_ERROR,
        &format!(
            "MCP_OUTCOME_UNKNOWN: no complete reply from the Ferryx MCP server; the request may \
             have taken effect, so check before repeating it: {err}"
        ),
    )
}

fn send_bridge_request(
    runtime: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    endpoint: &str,
    bearer_token: &str,
    payload: &str,
    timeout: Duration,
) -> Result<reqwest::Response, reqwest::Error> {
    runtime.block_on(async {
        client
            .post(endpoint)
            .timeout(timeout)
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

    // No idle connections are kept: a server restart would break a reused one after the request was
    // written, while a new connection is refused and the request can safely be sent again.
    let client = match reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_max_idle_per_host(0)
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
    let mut endpoint = mcp_endpoint(&current_config);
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
        let timeout = if parsed_req.as_ref().is_some_and(|r| r.method == "tools/call") {
            TOOL_CALL_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        };
        let req_id = parsed_req.and_then(|r| r.id).unwrap_or(Value::Null);

        if !accepts_requests(&current_config) {
            // The server may have been enabled in Settings since the config was last read.
            if let Some(Ok(reloaded)) = config_path.map(load_config) {
                current_config = reloaded;
                endpoint = mcp_endpoint(&current_config);
            }
        }
        if !accepts_requests(&current_config) {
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
            timeout,
        );

        // Only these two prove the server did not act on the request. After a timeout or a lost
        // reply, sending it again could run the same tool twice.
        let should_retry = match &response {
            Ok(resp) => resp.status() == reqwest::StatusCode::UNAUTHORIZED,
            Err(err) => err.is_connect(),
        };
        if should_retry {
            if let Some(path) = config_path {
                if let Ok(reloaded) = load_config(path) {
                    current_config = reloaded;
                    endpoint = mcp_endpoint(&current_config);
                    if accepts_requests(&current_config) {
                        response = send_bridge_request(
                            &runtime,
                            &client,
                            &endpoint,
                            &current_config.bearer_token,
                            trimmed,
                            timeout,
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
                let body = match runtime.block_on(resp.text()) {
                    Ok(body) => body,
                    Err(err) => {
                        let _ = write_json_line(writer, &outcome_unknown_response(req_id, &err));
                        continue;
                    }
                };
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
                if !err.is_connect() {
                    let _ = write_json_line(writer, &outcome_unknown_response(req_id, &err));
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

    if !saw_any_line && !accepts_requests(&current_config) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::config::save_config;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    /// Hands the bridge one line per read and calls `before` with the line's index first, which
    /// is after the bridge has answered the previous line.
    struct LineByLine<F> {
        lines: Vec<&'static str>,
        next: usize,
        before: F,
    }

    impl<F: FnMut(usize)> Read for LineByLine<F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(line) = self.lines.get(self.next) else {
                return Ok(0);
            };
            (self.before)(self.next);
            self.next += 1;
            let line = format!("{line}\n");
            buf[..line.len()].copy_from_slice(line.as_bytes());
            Ok(line.len())
        }
    }

    fn run_bridge(
        config: &McpConfig,
        config_path: &Path,
        lines: Vec<&'static str>,
        before: impl FnMut(usize),
    ) -> Vec<Value> {
        let mut reader = BufReader::new(LineByLine {
            lines,
            next: 0,
            before,
        });
        let mut output = Vec::new();
        let code =
            run_stdio_bridge_with_io_and_path(config, Some(config_path), &mut reader, &mut output);
        assert_eq!(code, 0);
        String::from_utf8(output)
            .expect("utf8 stdout")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json-rpc response"))
            .collect()
    }

    fn read_request(stream: &TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut content_length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).expect("request header");
            let header = header.trim().to_ascii_lowercase();
            if header.is_empty() {
                break;
            }
            if let Some(value) = header.strip_prefix("content-length:") {
                content_length = value.trim().parse().expect("content length");
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).expect("request body");
        String::from_utf8(body).expect("utf8 request body")
    }

    /// Serves one raw HTTP response per connection and records every request body it received.
    fn scripted_server(replies: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind scripted server");
        let port = listener.local_addr().expect("local addr").port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let body = read_request(&stream);
                log.lock().expect("request log").push(body);
                let reply = replies.next().unwrap_or_default();
                stream.write_all(reply.as_bytes()).expect("write reply");
            }
        });
        (port, received)
    }

    fn http_reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn enabled_config(port: u16) -> McpConfig {
        McpConfig {
            enabled: true,
            port,
            bearer_token: "saved-token".into(),
        }
    }

    #[test]
    fn bridge_started_while_disabled_works_once_the_server_is_enabled() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp_config.json");
        let reply = http_reply("200 OK", r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
        let (port, received) = scripted_server(vec![reply]);

        let responses = run_bridge(
            &McpConfig::default(),
            &path,
            vec![
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            ],
            |line| {
                if line == 1 {
                    save_config(&path, &enabled_config(port)).expect("enable");
                }
            },
        );

        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["error"]["code"], SERVER_DISABLED_ERROR);
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));
        assert_eq!(received.lock().expect("request log").len(), 1);
    }

    #[test]
    fn bridge_recovers_after_the_server_is_turned_off_and_on() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp_config.json");
        let (port, received) = scripted_server(vec![
            http_reply("401 Unauthorized", "{}"),
            http_reply("200 OK", r#"{"jsonrpc":"2.0","id":3,"result":{}}"#),
        ]);
        save_config(&path, &McpConfig::default()).expect("disable");

        let responses = run_bridge(
            &enabled_config(port),
            &path,
            vec![
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            ],
            |line| {
                if line == 2 {
                    save_config(&path, &enabled_config(port)).expect("enable");
                }
            },
        );

        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["error"]["code"], SERVER_UNAVAILABLE_ERROR);
        assert_eq!(responses[1]["error"]["code"], SERVER_DISABLED_ERROR);
        assert_eq!(responses[2]["id"], 3);
        assert_eq!(responses[2]["result"], json!({}));
        assert_eq!(received.lock().expect("request log").len(), 2);
    }

    #[test]
    fn tool_call_with_a_lost_reply_is_not_sent_again() {
        let truncated = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{".to_string();
        for lost_reply in [String::new(), truncated] {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("mcp_config.json");
            let (port, received) = scripted_server(vec![lost_reply]);
            save_config(&path, &enabled_config(port)).expect("save config");

            let responses = run_bridge(
                &enabled_config(port),
                &path,
                vec![r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#],
                |_| {},
            );

            assert_eq!(responses.len(), 1);
            assert_eq!(responses[0]["id"], 1);
            let message = responses[0]["error"]["message"].as_str().expect("error");
            assert!(message.starts_with("MCP_OUTCOME_UNKNOWN"), "{message}");
            assert_eq!(received.lock().expect("request log").len(), 1);
        }
    }

    #[test]
    fn tool_call_that_never_reached_the_server_is_sent_to_the_saved_port() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp_config.json");
        let reply = http_reply("200 OK", r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
        let (port, received) = scripted_server(vec![reply]);
        save_config(&path, &enabled_config(port)).expect("save config");

        let responses = run_bridge(
            &enabled_config(0),
            &path,
            vec![r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#],
            |_| {},
        );

        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["result"], json!({}));
        assert_eq!(received.lock().expect("request log").len(), 1);
    }
}
