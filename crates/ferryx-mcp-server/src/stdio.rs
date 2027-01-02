use crate::config::{load_config, resolve_default_mcp_config_path, McpConfig};
use crate::protocol::{
    JsonRpcRequest, JsonRpcResponse, PARSE_ERROR, SERVER_DISABLED_ERROR, SERVER_UNAVAILABLE_ERROR,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

const MAX_STDIO_LINE_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Outlasts the slowest tools: opening a terminal on an SSH host may take the daemon 420 s, and
/// a browser act waits up to 300 s for its postcondition.
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(600);
const MCP_DISABLED_MESSAGE: &str = "MCP_DISABLED: Ferryx built-in MCP server is disabled. \
    Enable it in Settings → MCP Server.";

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

/// The arguments that name what a tool acts on. Calls with the same target keep their order.
fn tool_call_target(request: &JsonRpcRequest) -> Option<String> {
    let arguments = request.params.as_ref()?.get("arguments")?;
    ["sessionId", "browserId", "workspaceId"]
        .into_iter()
        .find_map(|key| arguments.get(key)?.as_str())
        .map(str::to_string)
}

struct Bridge<'a> {
    runtime: tokio::runtime::Runtime,
    client: reqwest::Client,
    config: Mutex<McpConfig>,
    config_path: Option<&'a Path>,
    writer: Mutex<&'a mut (dyn Write + Send)>,
}

impl Bridge<'_> {
    fn respond(&self, response: &JsonRpcResponse) {
        let _ = write_json_line(&mut **self.writer.lock(), response);
    }

    fn reload_config(&self) -> Option<McpConfig> {
        let mut config = self.config.lock();
        *config = load_config(self.config_path?).ok()?;
        Some(config.clone())
    }

    fn send(
        &self,
        config: &McpConfig,
        payload: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, reqwest::Error> {
        self.runtime.block_on(async {
            self.client
                .post(mcp_endpoint(config))
                .timeout(timeout)
                .bearer_auth(&config.bearer_token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("x-ferryx-mcp-client", "ferryx-mcp-stdio")
                .body(payload.to_string())
                .send()
                .await
        })
    }

    /// Forward one stdin line to the MCP server and write its answer.
    fn forward(&self, line: &str, request: Option<&JsonRpcRequest>) {
        let is_notification = request.is_some_and(|r| r.id.is_none());
        let timeout = if request.is_some_and(|r| r.method == "tools/call") {
            TOOL_CALL_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        };
        let req_id = request.and_then(|r| r.id.clone()).unwrap_or(Value::Null);

        let mut config = self.config.lock().clone();
        if !accepts_requests(&config) {
            // The server may have been enabled in Settings since the config was last read.
            config = self.reload_config().unwrap_or(config);
        }
        if !accepts_requests(&config) {
            if !is_notification {
                self.respond(&error_response_for_config(
                    req_id,
                    SERVER_DISABLED_ERROR,
                    MCP_DISABLED_MESSAGE,
                ));
            }
            return;
        }

        if serde_json::from_str::<Value>(line).is_err() {
            self.respond(&error_response_for_config(
                Value::Null,
                PARSE_ERROR,
                "malformed JSON-RPC input on stdin",
            ));
            return;
        }

        let mut response = self.send(&config, line, timeout);

        // Only a 401 and a failed connect prove the server did not act on the request. After a
        // timeout or a lost reply, sending it again could run the same tool twice.
        let (stale_config, not_executed) = match &response {
            Ok(resp) => {
                let unauthorized = resp.status() == reqwest::StatusCode::UNAUTHORIZED;
                (unauthorized, unauthorized)
            }
            // Another program may hold the old port, so any failure rereads the saved one.
            Err(err) => (true, err.is_connect()),
        };
        if stale_config {
            if let Some(reloaded) = self.reload_config() {
                config = reloaded;
                if not_executed && accepts_requests(&config) {
                    response = self.send(&config, line, timeout);
                }
            }
        }

        if is_notification {
            return;
        }
        let resp = match response {
            // Notification accepted (no JSON-RPC response line required).
            Ok(resp) if resp.status() == reqwest::StatusCode::ACCEPTED => return,
            Ok(resp) => resp,
            Err(err) if err.is_connect() => {
                let endpoint = mcp_endpoint(&config);
                self.respond(&error_response_for_config(
                    req_id,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!(
                        "MCP_UNAVAILABLE: Ferryx desktop MCP server unreachable at \
                         {endpoint}: {err}"
                    ),
                ));
                return;
            }
            Err(err) => {
                self.respond(&outcome_unknown_response(req_id, &err));
                return;
            }
        };
        let status = resp.status();
        match self.runtime.block_on(resp.text()) {
            Ok(body) => match serde_json::from_str::<JsonRpcResponse>(&body) {
                Ok(parsed) => self.respond(&parsed),
                Err(_) => self.respond(&error_response_for_config(
                    req_id,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!("MCP_HTTP_ERROR ({status}): {body}"),
                )),
            },
            Err(err) => self.respond(&outcome_unknown_response(req_id, &err)),
        }
    }
}

/// A tool call running beside the stdin loop. `cancelled` dies with the call's thread.
struct ToolCall<'scope> {
    id: Option<Value>,
    target: Option<String>,
    cancelled: Weak<AtomicBool>,
    handle: Option<ScopedJoinHandle<'scope, ()>>,
}

/// Process newline-delimited JSON-RPC from `reader` and write responses to `writer`.
///
/// Extracted so unit/integration tests can exercise the exact stdio bridge protocol cleanly
/// without spawning an external GUI process.
pub fn run_stdio_bridge_with_io(
    config: &McpConfig,
    reader: &mut dyn BufRead,
    writer: &mut (dyn Write + Send),
) -> i32 {
    run_stdio_bridge_with_io_and_path(config, None, reader, writer)
}

fn run_stdio_bridge_with_io_and_path(
    config: &McpConfig,
    config_path: Option<&Path>,
    reader: &mut dyn BufRead,
    writer: &mut (dyn Write + Send),
) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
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
    // Loopback MCP calls must bypass HTTP_PROXY/ALL_PROXY so proxies cannot intercept local tokens.
    let client = match reqwest::Client::builder()
        .no_proxy()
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

    let bridge = Bridge {
        runtime,
        client,
        config: Mutex::new(config.clone()),
        config_path,
        writer: Mutex::new(writer),
    };
    // Leaving the scope waits for the calls still running, so their answers are written first.
    std::thread::scope(|scope| run_stdin_loop(scope, &bridge, reader))
}

fn run_stdin_loop<'scope>(
    scope: &'scope Scope<'scope, '_>,
    bridge: &'scope Bridge<'_>,
    reader: &mut dyn BufRead,
) -> i32 {
    let mut raw_line = Vec::new();
    let mut saw_any_line = false;
    let mut calls: Vec<ToolCall<'scope>> = Vec::new();

    loop {
        match read_bounded_line(reader, &mut raw_line, MAX_STDIO_LINE_BYTES) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::TooLong) => {
                saw_any_line = true;
                bridge.respond(&error_response_for_config(
                    Value::Null,
                    PARSE_ERROR,
                    &format!(
                        "JSON-RPC request line exceeds maximum allowed size of \
                         {MAX_STDIO_LINE_BYTES} bytes"
                    ),
                ));
                continue;
            }
            Ok(BoundedLine::Line) => {}
            Err(err) => {
                bridge.respond(&error_response_for_config(
                    Value::Null,
                    SERVER_UNAVAILABLE_ERROR,
                    &format!("MCP_BRIDGE_STDIN_ERROR: {err}"),
                ));
                return 1;
            }
        }

        let line = match std::str::from_utf8(&raw_line) {
            Ok(s) => s,
            Err(_) => {
                saw_any_line = true;
                bridge.respond(&error_response_for_config(
                    Value::Null,
                    PARSE_ERROR,
                    "malformed UTF-8 JSON-RPC input on stdin",
                ));
                continue;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_any_line = true;

        let request = serde_json::from_str::<JsonRpcRequest>(trimmed).ok();
        calls.retain(|call| call.cancelled.strong_count() > 0);
        match request {
            // A tool may run for minutes, so it must not hold up the lines behind it.
            Some(request) if request.method == "tools/call" && request.id.is_some() => {
                let target = tool_call_target(&request);
                let previous = calls
                    .iter_mut()
                    .rev()
                    .find(|call| target.is_some() && call.target == target)
                    .and_then(|call| call.handle.take());
                let cancelled = Arc::new(AtomicBool::new(false));
                let id = request.id.clone();
                let weak_cancelled = Arc::downgrade(&cancelled);
                let line = trimmed.to_string();
                let handle = scope.spawn(move || {
                    if let Some(previous) = previous {
                        let _ = previous.join();
                    }
                    if !cancelled.load(Ordering::Acquire) {
                        bridge.forward(&line, Some(&request));
                    }
                });
                calls.push(ToolCall {
                    id,
                    target,
                    cancelled: weak_cancelled,
                    handle: Some(handle),
                });
            }
            request => {
                if let Some(request) = &request {
                    if request.method == "notifications/cancelled" {
                        let id = request.params.as_ref().and_then(|p| p.get("requestId"));
                        for call in calls.iter().filter(|call| call.id.as_ref() == id) {
                            if let Some(cancelled) = call.cancelled.upgrade() {
                                cancelled.store(true, Ordering::Release);
                            }
                        }
                    }
                }
                bridge.forward(trimmed, request.as_ref());
            }
        }
    }

    if !saw_any_line && !accepts_requests(&bridge.config.lock()) {
        bridge.respond(&error_response_for_config(
            Value::Null,
            SERVER_DISABLED_ERROR,
            MCP_DISABLED_MESSAGE,
        ));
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
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout();
    run_stdio_bridge_with_io_and_path(&config, Some(config_path), &mut stdin, &mut stdout)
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
    use crate::config::save_config;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::Mutex;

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

    const HOLD_LIMIT: Duration = Duration::from_secs(10);

    struct HoldingServer {
        port: u16,
        received: Arc<Mutex<Vec<String>>>,
        first_arrived: Receiver<()>,
        release_first: Sender<()>,
    }

    /// Answers every request at once except the first, which waits for `release_first`.
    fn holding_server() -> HoldingServer {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind holding server");
        let port = listener.local_addr().expect("local addr").port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let (arrived, first_arrived) = channel();
        let (release_first, released) = channel::<()>();
        std::thread::spawn(move || {
            let mut hold = Some(released);
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let body = read_request(&stream);
                let id = serde_json::from_str::<Value>(&body).expect("json body")["id"].clone();
                log.lock().expect("request log").push(body);
                let reply = if id.is_null() {
                    http_reply("202 Accepted", "")
                } else {
                    let answer = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                    http_reply("200 OK", &answer.to_string())
                };
                if let Some(released) = hold.take() {
                    std::thread::spawn(move || {
                        let _ = released.recv_timeout(HOLD_LIMIT);
                        stream.write_all(reply.as_bytes()).expect("write reply");
                    });
                    let _ = arrived.send(());
                } else {
                    stream.write_all(reply.as_bytes()).expect("write reply");
                }
            }
        });
        HoldingServer {
            port,
            received,
            first_arrived,
            release_first,
        }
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

    #[test]
    fn lost_reply_still_moves_later_requests_to_the_saved_port() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp_config.json");
        let (old_port, old_received) = scripted_server(vec![String::new()]);
        let reply = http_reply("200 OK", r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
        let (new_port, new_received) = scripted_server(vec![reply]);
        save_config(&path, &enabled_config(new_port)).expect("save config");

        let responses = run_bridge(
            &enabled_config(old_port),
            &path,
            vec![
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            ],
            |_| {},
        );

        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["error"]["code"], SERVER_UNAVAILABLE_ERROR);
        assert_eq!(responses[1]["result"], json!({}));
        assert_eq!(old_received.lock().expect("request log").len(), 1);
        assert_eq!(new_received.lock().expect("request log").len(), 1);
    }

    #[test]
    fn slow_tool_call_does_not_hold_up_later_requests() {
        let server = holding_server();
        let dir = tempfile::tempdir().expect("temp dir");

        let responses = run_bridge(
            &enabled_config(server.port),
            &dir.path().join("mcp_config.json"),
            vec![
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"slow"}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            ],
            |line| match line {
                1 => server
                    .first_arrived
                    .recv_timeout(HOLD_LIMIT)
                    .expect("tool call arrives"),
                2 => {
                    let _ = server.release_first.send(());
                }
                _ => {}
            },
        );

        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["id"], 2);
        assert!(responses.iter().any(|response| response["id"] == 1));
    }

    #[test]
    fn cancelled_tool_call_waiting_for_its_session_is_never_sent() {
        let server = holding_server();
        let dir = tempfile::tempdir().expect("temp dir");

        let responses = run_bridge(
            &enabled_config(server.port),
            &dir.path().join("mcp_config.json"),
            vec![
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"arguments":{"sessionId":"s"}}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"arguments":{"sessionId":"s"}}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            ],
            |line| match line {
                1 => server
                    .first_arrived
                    .recv_timeout(HOLD_LIMIT)
                    .expect("tool call arrives"),
                3 => {
                    let _ = server.release_first.send(());
                }
                _ => {}
            },
        );

        assert_eq!(responses.len(), 2);
        assert!(responses.iter().all(|response| response["id"] != 2));
        let received = server.received.lock().expect("request log");
        assert_eq!(received.len(), 3);
        assert!(received.iter().all(|body| !body.contains(r#""id":2"#)));
    }
}
