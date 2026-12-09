//! `ferryx browser mcp`: a stdio MCP server (JSON-RPC 2.0, one message per line).
//!
//! It answers `initialize`, `ping`, `tools/list` and `tools/call`. Tools are the catalog's
//! canonical browser tools (MCP name: the [`ToolId`] with `.` replaced by `_`, for example
//! `browser_act`) that this platform supports, plus two controller tools for asking the
//! desktop user for an origin grant and waiting on the answer.
//!
//! A tool call is translated by the pipe adapter ([`super::pipe::translate`]) into the same
//! request `ferryx browser <cmd>` sends and is admitted by the running app on the one CLI
//! authority path, with the paired controller credential. There is no policy in this module:
//! a revoked controller or a missing grant comes back as a tool error carrying the app's code.

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncWrite};

use super::catalog::{Platform, ToolId};
use super::pipe::{self, CallError, FrameError, Transport, MAX_FRAME_BYTES};

/// Protocol revisions this server speaks; the first is offered when the client asks for another.
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// An advertised tool: its MCP name, the pipe op it runs and how it is described.
struct McpTool {
    name: String,
    op: &'static str,
    description: &'static str,
    schema: Value,
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

fn tab_schema() -> Value {
    object_schema(json!({ "tab_id": { "type": "string", "description": "Browser tab id from browser_list" } }), &["tab_id"])
}

/// One end of an act `drag`: an observed element ref or a viewport point in CSS pixels.
fn drag_end_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ref": { "type": "string" },
            "x": { "type": "number" },
            "y": { "type": "number" },
        },
    })
}

fn wait_condition_schema() -> Value {
    json!({
        "type": "object",
        "description": "Page state to wait for: {\"text\"}, {\"selector\"}, {\"fragment\"} (URL contains) or {\"state\"} (load state), optionally with \"timeoutMs\"",
    })
}

/// A catalog tool exposed over MCP: its id, the pipe op it runs, a description and its schema.
type CatalogTool = (ToolId, &'static str, &'static str, Value);

/// Catalog tools exposed over MCP, with the pipe op each one runs.
fn catalog_tools() -> Vec<CatalogTool> {
    vec![
        (ToolId::List, "list", "List the browser tabs this controller may see", object_schema(json!({}), &[])),
        (
            ToolId::Open,
            "open",
            "Open a new browser tab at a URL",
            object_schema(
                json!({
                    "url": { "type": "string" },
                    "workspace_id": { "type": "string" },
                    "worktree_path": { "type": "string" },
                }),
                &["url"],
            ),
        ),
        (
            ToolId::Snapshot,
            "observe",
            "Observe a tab: interactive elements with refs for browser_act, or with mode \"text\" the page in reading order (headings, landmarks, [ref] role \"name\" lines and visible text; form values are never read)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "mode": { "type": "string", "enum": ["elements", "text"] },
                    "max_chars": { "type": "integer", "minimum": 1, "maximum": 200000 },
                }),
                &["tab_id"],
            ),
        ),
        (
            ToolId::Act,
            "act",
            "Act on an element ref from the latest observe of the same generation; BROWSER_DIALOG_BLOCKING (details: type, message) means a page dialog nobody answered blocks the page: set a dialog policy or ask the user",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "generation": { "type": "integer", "minimum": 0 },
                    "action": {
                        "type": "object",
                        "properties": {
                            "kind": {
                                "type": "string",
                                "enum": ["click", "dblclick", "hover", "focus", "check", "uncheck", "scroll_into_view", "select", "fill", "type", "keypress", "scroll", "drag"],
                            },
                            "ref": { "type": "string" },
                            "value": { "type": "string" },
                            "text": { "type": "string" },
                            "key": { "type": "string" },
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "from": drag_end_schema(),
                            "to": drag_end_schema(),
                        },
                        "required": ["kind"],
                    },
                    "postcondition": wait_condition_schema(),
                }),
                &["tab_id", "generation", "action"],
            ),
        ),
        (
            ToolId::Navigate,
            "navigate",
            "Navigate a tab to a URL",
            object_schema(json!({ "tab_id": { "type": "string" }, "url": { "type": "string" } }), &["tab_id", "url"]),
        ),
        (ToolId::Back, "back", "Go back in a tab's history", tab_schema()),
        (ToolId::Forward, "forward", "Go forward in a tab's history", tab_schema()),
        (ToolId::Reload, "reload", "Reload a tab", tab_schema()),
        (ToolId::Close, "close", "Close a tab", tab_schema()),
        (
            ToolId::Wait,
            "wait",
            "Wait until a tab shows a page state",
            object_schema(
                json!({ "tab_id": { "type": "string" }, "condition": wait_condition_schema() }),
                &["tab_id", "condition"],
            ),
        ),
        (
            ToolId::Eval,
            "eval",
            "Evaluate a script in a tab (needs an eval grant); BROWSER_DIALOG_BLOCKING (details: type, message) means a page dialog nobody answered blocks the page",
            object_schema(json!({ "tab_id": { "type": "string" }, "script": { "type": "string" } }), &["tab_id", "script"]),
        ),
        (
            ToolId::Upload,
            "upload",
            "Attach a local file to an observed file input (needs one-shot file capability)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "path": { "type": "string" },
                    "ref": { "type": "string" },
                    "generation": { "type": "integer", "minimum": 1 },
                }),
                &["tab_id", "path", "ref", "generation"],
            ),
        ),
        (
            ToolId::NativeInput,
            "native",
            "Dispatch trusted (isTrusted) native input on a desktop tab of either engine (needs one-shot native capability)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "action": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["key", "type", "click"] },
                            "key": { "type": "string" },
                            "text": { "type": "string" },
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "click_count": { "type": "integer", "minimum": 1, "maximum": 3 },
                        },
                        "required": ["kind"],
                    },
                }),
                &["tab_id", "action"],
            ),
        ),
        (
            ToolId::RequestHelp,
            "request_help",
            "Hand tab control back to the desktop user without closing the tab",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "reason": { "type": "string" },
                }),
                &["tab_id"],
            ),
        ),
        (ToolId::GetState, "get_state", "Read a tab's URL, title, engine and visibility", tab_schema()),
        (
            ToolId::Console,
            "console",
            "Read a tab's console messages (needs a read grant)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "errors_only": { "type": "boolean" },
                    "clear": { "type": "boolean" },
                }),
                &["tab_id"],
            ),
        ),
        (ToolId::CookiesRead, "cookies", "List a tab's cookies (needs an eval grant)", tab_schema()),
        (
            ToolId::StorageRead,
            "storage",
            "Read a tab's localStorage or sessionStorage (needs an eval grant); no key reads all",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["local", "session"] },
                    "key": { "type": "string" },
                }),
                &["tab_id"],
            ),
        ),
        (
            ToolId::DialogList,
            "dialog_list",
            "List a tab's recent JavaScript dialogs; until a dialog policy is set the user answers them (handled: false, action: native)",
            tab_schema(),
        ),
        (
            ToolId::DialogRespond,
            "dialog_respond",
            "Accept or dismiss the dialog a tab's dialog policy last answered; with no policy set the user answers dialogs and there is none",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["accept", "dismiss"] },
                    "prompt_text": { "type": "string" },
                }),
                &["tab_id", "action"],
            ),
        ),
        (ToolId::DownloadList, "download_list", "List downloads from tabs this controller may see", object_schema(json!({}), &[])),
        (
            ToolId::Focus,
            "focus",
            "Bring a tab's window to the front (needs a native capability; a session approval covers later calls)",
            tab_schema(),
        ),
        (
            ToolId::TabActivate,
            "tab_activate",
            "Make a tab the active tab (needs a native capability; a session approval covers later calls)",
            tab_schema(),
        ),
        (
            ToolId::Screenshot,
            "screenshot",
            "Capture a tab as a PNG image. Without `path` it is saved to the controller's agent screenshot folder with no approval; another path needs a file capability for that path",
            object_schema(json!({ "tab_id": { "type": "string" }, "path": { "type": "string" } }), &["tab_id"]),
        ),
        (
            ToolId::NetworkList,
            "network",
            "List a Chromium tab's recent requests (url, method, status, type, timing, size; credential headers and cookies redacted). Recording starts with the first call; needs a read grant, and a frame's requests its own origin's grant. System webview tabs are refused with reason system_webview",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                    "clear": { "type": "boolean" },
                }),
                &["tab_id"],
            ),
        ),
        (
            ToolId::NetworkBody,
            "network_body",
            "Read one logged response body by request id, capped at max_bytes (default 64 KiB, at most 1 MiB); needs an eval grant",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "request_id": { "type": "string" },
                    "max_bytes": { "type": "integer", "minimum": 1, "maximum": 1048576 },
                }),
                &["tab_id", "request_id"],
            ),
        ),
        (
            ToolId::ViewportSet,
            "viewport_set",
            "Emulate a device in a Chromium tab: viewport size in CSS pixels, pixel ratio, mobile layout, touch input and optionally the user agent, until viewport_reset",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "width": { "type": "integer", "minimum": 1, "maximum": 10000 },
                    "height": { "type": "integer", "minimum": 1, "maximum": 10000 },
                    "device_scale_factor": { "type": "number", "exclusiveMinimum": 0, "maximum": 10 },
                    "mobile": { "type": "boolean" },
                    "touch": { "type": "boolean" },
                    "user_agent": { "type": "string" },
                }),
                &["tab_id", "width", "height"],
            ),
        ),
        (ToolId::ViewportReset, "viewport_reset", "End a Chromium tab's device emulation", tab_schema()),
    ]
}

/// Every tool this server advertises on the running platform.
fn tools() -> Vec<McpTool> {
    let platform = Platform::current();
    let mut tools: Vec<McpTool> = catalog_tools()
        .into_iter()
        .filter(|(tool, ..)| tool.spec().check_platform(platform).is_ok())
        .map(|(tool, op, description, schema)| McpTool {
            name: tool.as_str().replace('.', "_"),
            op,
            description,
            schema,
        })
        .collect();
    tools.push(McpTool {
        name: "browser_request_grant".into(),
        op: "grant",
        description: "Ask the desktop user for an exact-origin grant; returns a pending approval id",
        schema: object_schema(
            json!({
                "origin": { "type": "string" },
                "scopes": { "type": "array", "items": { "type": "string", "enum": ["read", "interact", "eval"] } },
            }),
            &["origin", "scopes"],
        ),
    });
    tools.push(McpTool {
        name: "browser_request_capability".into(),
        op: "request_capability",
        description: "Ask the desktop user for a one-time file or native capability (screenshot to a path, focus, tab activate, upload, native input); returns a pending approval id",
        schema: object_schema(
            json!({
                "tool": { "type": "string", "description": "Tool name, for example browser_screenshot or browser_focus" },
                "path": { "type": "string", "description": "The one file a file tool may use" },
            }),
            &["tool"],
        ),
    });
    tools.push(McpTool {
        name: "browser_await_approval".into(),
        op: "await",
        description: "Wait until the desktop user resolves an approval",
        schema: object_schema(json!({ "approval_id": { "type": "string" } }), &["approval_id"]),
    });
    tools
}

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

fn tool_result(outcome: Result<Value, CallError>) -> Value {
    match outcome {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "structuredContent": value,
            "isError": false,
        }),
        Err(error) => json!({
            "content": [{ "type": "text", "text": format!("{}: {}", error.code, error.message) }],
            "structuredContent": error,
            "isError": true,
        }),
    }
}

fn initialize(params: Option<&Value>) -> Value {
    let requested = params.and_then(|params| params.get("protocolVersion")).and_then(Value::as_str);
    let version = requested.filter(|version| PROTOCOL_VERSIONS.contains(version)).unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "ferryx-browser", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn list_tools() -> Value {
    let tools: Vec<Value> = tools()
        .into_iter()
        .map(|tool| json!({ "name": tool.name, "description": tool.description, "inputSchema": tool.schema }))
        .collect();
    json!({ "tools": tools })
}

async fn call_tool<T: Transport>(transport: &T, id: Value, params: Option<&Value>) -> Value {
    let Some(name) = params.and_then(|params| params.get("name")).and_then(Value::as_str) else {
        return rpc_error(id, INVALID_PARAMS, "tools/call needs a tool name", None);
    };
    let Some(tool) = tools().into_iter().find(|tool| tool.name == name) else {
        return rpc_error(id, INVALID_PARAMS, "unknown tool", Some(json!({ "name": name })));
    };
    let arguments = match params.and_then(|params| params.get("arguments")) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return rpc_error(id, INVALID_PARAMS, "tool arguments must be an object", None),
    };
    let outcome = match pipe::translate(tool.op, &arguments) {
        Ok(call) => pipe::execute(transport, call).await,
        Err(error) => Err(error),
    };
    if tool.op == "screenshot" {
        return result(id, screenshot_result(outcome).await);
    }
    result(id, tool_result(outcome))
}

/// Longest edge and pixel count of a screenshot returned inline.
const MAX_IMAGE_EDGE: u32 = 2048;
const MAX_IMAGE_PIXELS: u64 = 4_000_000;

/// The saved PNG, scaled down to the inline limits and base64 encoded.
fn inline_png(path: &str) -> Result<String, String> {
    use base64::Engine as _;
    let image = image::open(path).map_err(|error| format!("cannot read screenshot {path}: {error}"))?;
    let (width, height) = (image.width().max(1), image.height().max(1));
    let edge = f64::from(MAX_IMAGE_EDGE) / f64::from(width.max(height));
    let area = (MAX_IMAGE_PIXELS as f64 / (f64::from(width) * f64::from(height))).sqrt();
    let scale = edge.min(area).min(1.0);
    let image = if scale < 1.0 {
        let fit = |side: u32| ((f64::from(side) * scale).floor() as u32).max(1);
        image.resize_exact(fit(width), fit(height), image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .map_err(|error| format!("cannot encode screenshot: {error}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()))
}

/// A screenshot tool result: the saved path as text plus the image itself.
async fn screenshot_result(outcome: Result<Value, CallError>) -> Value {
    let Ok(value) = &outcome else { return tool_result(outcome) };
    let Some(path) = value.get("path").and_then(Value::as_str).map(str::to_string) else {
        return tool_result(outcome);
    };
    let encoded = tokio::task::spawn_blocking(move || inline_png(&path))
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    match encoded {
        Ok(data) => {
            let mut answer = tool_result(outcome);
            if let Some(content) = answer["content"].as_array_mut() {
                content.push(json!({ "type": "image", "data": data, "mimeType": "image/png" }));
            }
            answer
        }
        Err(message) => tool_result(Err(CallError {
            code: "BROWSER_SCREENSHOT_UNREADABLE".into(),
            message,
            details: Some(value.clone()),
        })),
    }
}

/// Answers one JSON-RPC message; notifications get no response.
pub(crate) async fn handle<T: Transport>(transport: &T, frame: Result<Value, FrameError>) -> Option<Value> {
    let message = match frame {
        Ok(message) => message,
        Err(error) => {
            let code = match error {
                FrameError::Malformed(_) => PARSE_ERROR,
                FrameError::TooLarge { .. } => INVALID_REQUEST,
            };
            let message = match error {
                FrameError::Malformed(_) => "Parse error",
                FrameError::TooLarge { .. } => "Invalid Request: message too large",
            };
            return Some(rpc_error(Value::Null, code, message, Some(json!({ "code": error.code() }))));
        }
    };
    let Value::Object(message) = message else {
        return Some(rpc_error(Value::Null, INVALID_REQUEST, "Invalid Request", None));
    };
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str);
    let (Some(method), true) = (method, message.get("jsonrpc").and_then(Value::as_str) == Some("2.0")) else {
        return Some(rpc_error(id.unwrap_or(Value::Null), INVALID_REQUEST, "Invalid Request", None));
    };
    // A message without an id is a notification (`notifications/initialized` and others).
    let id = id?;
    let params = message.get("params");
    Some(match method {
        "initialize" => result(id, initialize(params)),
        "ping" => result(id, json!({})),
        "tools/list" => result(id, list_tools()),
        "tools/call" => call_tool(transport, id, params).await,
        _ => rpc_error(id, METHOD_NOT_FOUND, "Method not found", None),
    })
}

/// Runs the server over any reader/writer pair until EOF.
pub(crate) async fn run<T, R, W>(transport: &T, reader: R, writer: W, max: usize) -> std::io::Result<()>
where
    T: Transport,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pipe::serve(reader, writer, max, move |frame| async move { handle(transport, frame).await }).await
}

/// `ferryx browser mcp`: serves stdin/stdout as the selected controller.
pub async fn run_stdio(controller: Option<String>) -> Result<(), String> {
    let transport = pipe::SocketTransport::new(controller);
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    run(&transport, stdin, tokio::io::stdout(), MAX_FRAME_BYTES)
        .await
        .map_err(|error| format!("browser MCP server I/O failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::agent::pipe::tests::FakeTransport;
    use crate::browser::agent::wire::AgentRequest;

    async fn exchange(transport: &impl Transport, message: Value) -> Value {
        handle(transport, Ok(message)).await.expect("a request gets a response")
    }

    fn call(id: u64, name: &str, arguments: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
    }

    #[tokio::test]
    async fn initialize_negotiates_a_supported_version_and_names_the_server() {
        let fake = FakeTransport::default();
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26", "capabilities": {} } });
        let response = exchange(&fake, request).await;
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(response["result"]["serverInfo"]["name"], "ferryx-browser");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        let unknown = json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "1999-01-01" } });
        assert_eq!(exchange(&fake, unknown).await["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[tokio::test]
    async fn notifications_get_no_response() {
        let fake = FakeTransport::default();
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle(&fake, Ok(initialized)).await.is_none());
    }

    #[tokio::test]
    async fn tools_list_advertises_catalog_tools_with_object_schemas() {
        let fake = FakeTransport::default();
        let response = exchange(&fake, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
        let tools = response["result"]["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "tool names are unique: {names:?}");
        assert!(names.iter().all(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '_')));
        for expected in [
            "browser_list",
            "browser_snapshot",
            "browser_act",
            "browser_navigate",
            "browser_upload",
            "browser_native_input",
            "browser_request_help",
            "browser_request_grant",
            "browser_request_capability",
            "browser_get_state",
            "browser_console",
            "browser_network_list",
            "browser_network_body",
            "browser_viewport_set",
            "browser_viewport_reset",
            "browser_cookies_read",
            "browser_storage_read",
            "browser_dialog_list",
            "browser_dialog_respond",
            "browser_download_list",
            "browser_focus",
            "browser_tab_activate",
        ] {
            assert!(names.contains(&expected), "{expected} is advertised: {names:?}");
        }
        assert!(tools.iter().all(|tool| tool["inputSchema"]["type"] == "object"));
    }

    #[tokio::test]
    async fn tool_calls_run_the_cli_request_and_report_refusals_as_tool_errors() {
        let fake = FakeTransport::default();
        let listed = exchange(&fake, call(1, "browser_list", json!({}))).await;
        assert_eq!(listed["result"]["isError"], false);
        assert_eq!(listed["result"]["structuredContent"]["type"], "list");
        let refused = exchange(&fake, call(2, "browser_snapshot", json!({ "tab_id": "t1" }))).await;
        assert_eq!(refused["result"]["isError"], true);
        assert_eq!(refused["result"]["structuredContent"]["code"], "BROWSER_FORBIDDEN");
        let invalid = exchange(&fake, call(3, "browser_snapshot", json!({}))).await;
        assert_eq!(invalid["result"]["isError"], true);
        assert_eq!(fake.seen.borrow().len(), 2, "an invalid call is not sent");
    }

    #[tokio::test]
    async fn screenshot_returns_a_capped_png_image_block() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = FakeTransport::default();
        *fake.screenshot_dir.borrow_mut() = Some(dir.path().to_path_buf());
        let shot = exchange(&fake, call(1, "browser_screenshot", json!({ "tab_id": "t1" }))).await;
        assert_eq!(shot["result"]["isError"], false, "{shot}");
        let content = shot["result"]["content"].as_array().expect("content");
        let image = content.iter().find(|block| block["type"] == "image").expect("image block");
        assert_eq!(image["mimeType"], "image/png");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image["data"].as_str().expect("base64 data"))
            .expect("valid base64");
        let decoded = image::load_from_memory(&bytes).expect("a PNG");
        // 3000x1000 is scaled to the 2048 px edge (and stays under 4 MP).
        assert_eq!((decoded.width(), decoded.height()), (2048, 682));
        assert_eq!(
            shot["result"]["structuredContent"]["path"],
            dir.path().join("fresh.png").to_string_lossy().as_ref()
        );
    }

    #[tokio::test]
    async fn request_capability_opens_an_approval_for_the_catalog_tool() {
        let fake = FakeTransport::default();
        let pending = exchange(
            &fake,
            call(1, "browser_request_capability", json!({ "tool": "browser_screenshot", "path": "/tmp/s.png" })),
        )
        .await;
        assert_eq!(pending["result"]["structuredContent"]["approvalId"], "a1", "{pending}");
        assert_eq!(
            *fake.agent_seen.borrow(),
            vec![AgentRequest::Grant {
                origin: None,
                scopes: Vec::new(),
                tool: Some("browser.screenshot".into()),
                path: Some("/tmp/s.png".into()),
            }]
        );
    }

    #[tokio::test]
    async fn protocol_errors_use_json_rpc_codes() {
        let fake = FakeTransport::default();
        let unknown_tool = exchange(&fake, call(1, "browser_teleport", json!({}))).await;
        assert_eq!(unknown_tool["error"]["code"], INVALID_PARAMS);
        let unknown_method = exchange(&fake, json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" })).await;
        assert_eq!(unknown_method["error"]["code"], METHOD_NOT_FOUND);
        let not_rpc = exchange(&fake, json!({ "id": 3, "method": "ping" })).await;
        assert_eq!(not_rpc["error"]["code"], INVALID_REQUEST);
        let malformed = handle(&fake, Err(FrameError::Malformed("eof".into()))).await.expect("answered");
        assert_eq!(malformed["id"], Value::Null);
        assert_eq!(malformed["error"]["code"], PARSE_ERROR);
        let oversized = handle(&fake, Err(FrameError::TooLarge { max: 1 })).await.expect("answered");
        assert_eq!(oversized["error"]["code"], INVALID_REQUEST);
        assert!(fake.seen.borrow().is_empty());
    }

    #[tokio::test]
    async fn stdio_framing_answers_in_order_and_skips_notifications() {
        let fake = FakeTransport::default();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"browser_list\"}}\n",
        );
        let mut output = Vec::new();
        run(&fake, input.as_bytes(), &mut output, MAX_FRAME_BYTES).await.expect("server runs to EOF");
        let ids: Vec<Value> = String::from_utf8(output)
            .expect("utf-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON line")["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(1), json!(2), json!(3)]);
    }

    /// The MCP adapter against the real browser CLI server: calls are admitted by the same
    /// controller authority as `ferryx browser <cmd>`, and a revoked controller is refused.
    #[cfg(all(feature = "desktop", any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    mod through_policy {
        use super::*;
        use crate::browser::agent::authority::AuthorityState;
        use crate::browser::agent::service::with_state_for_test;
        use crate::browser::agent::wire::{AgentRequest, AgentResponse};
        use crate::browser::agent::{ApprovalResolution, ControllerId, GrantScope};
        use crate::browser::{BrowserManager, BrowserProfileId, CreateBrowserRequest};
        use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse, ControllerAuth};
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::Instant;

        const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
        const ORIGIN: &str = "https://mcp-policy.test";

        struct ServerTransport {
            endpoint: PathBuf,
            auth: Option<ControllerAuth>,
        }

        impl Transport for ServerTransport {
            async fn browser(&self, request: BrowserCliRequest) -> Result<BrowserCliResponse, String> {
                crate::ipc::browser_cli::send_browser_cli_request_for_test(request, &self.endpoint, self.auth.clone())
                    .await
                    .map_err(|error| error.to_string())
            }

            async fn agent(&self, _request: AgentRequest) -> Result<AgentResponse, String> {
                Err("the controller sub-protocol is not exercised here".into())
            }

            fn screenshot_path(&self) -> Result<String, String> {
                Err("screenshots are not exercised here".into())
            }
        }

        fn pair(state: &mut AuthorityState) -> ControllerId {
            let now = Instant::now();
            let id = ControllerId::generate();
            let pairing = state.request_pairing(id, "mcp-policy", SECRET, now).expect("pairing request");
            state.resolve(pairing, ApprovalResolution::ApproveOnce, now).expect("pairing approved");
            id
        }

        fn grant_interact(state: &mut AuthorityState, id: ControllerId) {
            let now = Instant::now();
            let grant = state.request_origin_grant(id, ORIGIN, &[GrantScope::Interact], now).expect("grant request");
            state.resolve(grant, ApprovalResolution::ApproveOnce, now).expect("grant approved");
        }

        fn tool_code(response: &Value) -> Option<&str> {
            response["result"]["structuredContent"]["code"].as_str()
        }

        #[tokio::test]
        async fn mcp_calls_are_admitted_by_controller_policy_and_refused_after_revoke() {
            let app = tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let manager = Arc::new(BrowserManager::new());
            let session = manager
                .register_session(CreateBrowserRequest {
                    browser_id: None,
                    workspace_id: Some("mcp-policy".into()),
                    worktree_path: None,
                    url: format!("{ORIGIN}/form"),
                    profile: Some(BrowserProfileId::Default),
                    zoom_factor: None,
                    bounds: None,
                    visible: Some(true),
                })
                .expect("register session");
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let endpoint = temp_dir.path().join("browser.sock");
            crate::ipc::browser_cli::start_browser_cli_server_for_test(app.handle().clone(), Arc::clone(&manager), &endpoint)
                .expect("start browser CLI server");

            let id = with_state_for_test(pair);
            let controller = ServerTransport {
                endpoint,
                auth: Some(ControllerAuth { id: id.to_string(), secret: SECRET.into() }),
            };
            let tab = session.browser_id;

            // Policy runs: a paired controller without a grant sees no tabs and may not observe.
            let listed = exchange(&controller, call(1, "browser_list", json!({}))).await;
            assert_eq!(listed["result"]["isError"], false, "{listed}");
            let sessions = listed["result"]["structuredContent"]["sessions"].as_array().expect("sessions");
            assert!(sessions.iter().all(|summary| summary["browserId"] != json!(tab)), "{listed}");
            let observed = exchange(&controller, call(2, "browser_snapshot", json!({ "tab_id": tab }))).await;
            assert_eq!(observed["result"]["isError"], true, "{observed}");
            assert_eq!(tool_code(&observed), Some("BROWSER_FORBIDDEN"), "{observed}");

            // With an interact grant the act is admitted; it then fails at the page (the ref
            // was never observed), not at the authority.
            with_state_for_test(|state| grant_interact(state, id));
            let generation = manager.get_state(&tab).expect("session state").generation;
            let act = json!({ "tab_id": tab, "generation": generation, "action": { "kind": "click", "ref": "d1.1" } });
            let admitted = exchange(&controller, call(3, "browser_act", act.clone())).await;
            let admitted_code = tool_code(&admitted);
            for refusal in ["BROWSER_CONTROLLER_REVOKED", "BROWSER_FORBIDDEN", "BROWSER_CONTROLLER_PAIRING_REQUIRED"] {
                assert_ne!(admitted_code, Some(refusal), "{admitted}");
            }

            // Revoked: every call, act included, is refused by the authority.
            assert!(with_state_for_test(|state| state.revoke(&id, Instant::now())));
            let revoked = exchange(&controller, call(4, "browser_act", act)).await;
            assert_eq!(revoked["result"]["isError"], true, "{revoked}");
            assert_eq!(tool_code(&revoked), Some("BROWSER_CONTROLLER_REVOKED"), "{revoked}");
            let revoked_list = exchange(&controller, call(5, "browser_list", json!({}))).await;
            assert_eq!(tool_code(&revoked_list), Some("BROWSER_CONTROLLER_REVOKED"), "{revoked_list}");
        }
    }
}
