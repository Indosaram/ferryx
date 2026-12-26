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
use super::limits::AutomationLimit;
use super::pipe::{self, CallError, FrameError, Transport, MAX_FRAME_BYTES};

/// Protocol revisions this server speaks; the first is offered when the client asks for another.
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// The controller tool that waits for the desktop user's answer to an approval.
const AWAIT_APPROVAL_TOOL: &str = "browser_await_approval";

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
    object_schema(
        json!({ "tab_id": { "type": "string", "description": "Browser tab id from browser_list" } }),
        &["tab_id"],
    )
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

/// A tab chosen by id or by its position in browser_list order (exactly one).
fn tab_or_index_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tab_id": { "type": "string", "description": "Browser tab id from browser_list" },
            "index": { "type": "integer", "minimum": 0, "description": "Position in browser_list order, instead of tab_id" },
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
        (ToolId::List, "list", "List the browser tabs this controller may see; a tab marked suspended has no page loaded yet (restored or unloaded) and browser_lease loads it", object_schema(json!({}), &[])),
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
        (ToolId::Close, "close", "Close a tab, by tab_id or by index", tab_or_index_schema()),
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
            ToolId::Read,
            "read",
            "Extract a tab's content (needs a read grant; works on a background tab): format \"text\" (the main article distilled to plain text, the default), \"markdown\" (the main article distilled to markdown with title, byline, headings and links; navigation, sidebars and footers removed) or \"dom\" (the serialized DOM), bounded by max_chars. A page with no article returns best-effort text with a note",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "format": { "type": "string", "enum": ["text", "markdown", "dom"] },
                    "max_chars": { "type": "integer", "minimum": 1, "maximum": 200000 },
                }),
                &["tab_id"],
            ),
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
        (
            ToolId::TabLease,
            "lease",
            "Claim the tab's agent lease for this controller: answers the lease epoch and TTL. A suspended tab is loaded (hidden) first. BROWSER_DRIVER_BUSY means another controller holds it; interact tools need the lease",
            tab_schema(),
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
            "Make a tab the active tab, by tab_id or by index (needs a native capability; a session approval covers later calls)",
            tab_or_index_schema(),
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
        (
            ToolId::Identify,
            "identify",
            "Identify the tab this agent runs beside (the pane's linked tab), when this controller may see it",
            object_schema(json!({}), &[]),
        ),
        (
            ToolId::CookiesWrite,
            "cookies_write",
            "Set or clear one cookie of a tab's site (needs an eval grant for the tab's exact origin; domain and all-sites grants do not cover cookies)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["set", "clear"] },
                    "name": { "type": "string" },
                    "value": { "type": "string", "description": "Required for set" },
                    "domain": { "type": "string" },
                    "path": { "type": "string" },
                }),
                &["tab_id", "action", "name"],
            ),
        ),
        (
            ToolId::StorageWrite,
            "storage_write",
            "Set a key, or clear one key or all keys, in a tab's localStorage or sessionStorage (needs an eval grant for the tab's exact origin)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["local", "session"] },
                    "action": { "type": "string", "enum": ["set", "clear"] },
                    "key": { "type": "string" },
                    "value": { "type": "string", "description": "Required for set" },
                    "all": { "type": "boolean", "description": "With clear: every key instead of `key`" },
                    "url": { "type": "string" },
                    "domain": { "type": "string" },
                }),
                &["tab_id", "action"],
            ),
        ),
        (
            ToolId::DialogPolicy,
            "dialog_policy",
            "Answer a tab's future JavaScript dialogs automatically (accept or dismiss) instead of leaving them to the user",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "policy": { "type": "string", "enum": ["auto-accept", "auto-dismiss"] },
                }),
                &["tab_id", "policy"],
            ),
        ),
        (
            ToolId::DownloadStart,
            "download_start",
            "Download a URL with a tab's session to a local path (needs a read grant and a one-time file capability for that path)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "url": { "type": "string" },
                    "path": { "type": "string" },
                }),
                &["tab_id", "url", "path"],
            ),
        ),
        (
            ToolId::DownloadCancel,
            "download_cancel",
            "Cancel a download by its id from browser_download_list",
            object_schema(json!({ "id": { "type": "string" } }), &["id"]),
        ),
        (
            ToolId::Highlight,
            "highlight",
            "Outline the elements matching a CSS selector in a tab for the user to see",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "selector": { "type": "string" },
                    "duration_ms": { "type": "integer", "minimum": 0 },
                }),
                &["tab_id", "selector"],
            ),
        ),
        (
            ToolId::WaitFunction,
            "wait_function",
            "Wait until a script returns a truthy value in a tab (needs an eval grant)",
            object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "script": { "type": "string" },
                    "timeout_ms": { "type": "integer", "minimum": 0 },
                }),
                &["tab_id", "script"],
            ),
        ),
        (
            ToolId::StateExport,
            "state_export",
            "Save a tab's cookies and storage to a JSON file (needs an exact-origin eval grant and a one-time file capability for that path)",
            object_schema(json!({ "tab_id": { "type": "string" }, "path": { "type": "string" } }), &["tab_id", "path"]),
        ),
        (
            ToolId::StateImport,
            "state_import",
            "Load cookies and storage saved by browser_state_export into a tab (needs an exact-origin eval grant and a one-time file capability for that path)",
            object_schema(json!({ "tab_id": { "type": "string" }, "path": { "type": "string" } }), &["tab_id", "path"]),
        ),
        (
            ToolId::ExtensionsRead,
            "extensions",
            "List the browser profile's installed extensions",
            object_schema(json!({ "profile": { "type": "string" } }), &[]),
        ),
    ]
}

/// MCP tools named apart from their catalog id (the catalog tool already has the derived name).
fn alias_tools() -> Vec<McpTool> {
    vec![
        McpTool {
            name: "browser_tab_new".into(),
            op: "tab_new",
            description: "Open a new tab, at a URL or blank (the destination needs an interact grant)",
            schema: object_schema(
                json!({
                    "url": { "type": "string" },
                    "workspace_id": { "type": "string" },
                    "worktree_path": { "type": "string" },
                }),
                &[],
            ),
        },
        McpTool {
            name: "browser_lease_release".into(),
            op: "lease_release",
            description: "Release the tab's agent lease this controller holds; lease_epoch fences the release against a stale handle (BROWSER_STALE_LEASE)",
            schema: object_schema(
                json!({
                    "tab_id": { "type": "string" },
                    "lease_epoch": { "type": "integer", "minimum": 1 },
                }),
                &["tab_id"],
            ),
        },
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
    tools.extend(alias_tools());
    tools.push(McpTool {
        name: "browser_request_grant".into(),
        op: "grant",
        description: "Ask the desktop user for a grant; returns a pending approval id. `origin` is an exact origin (https://docs.example.com), a domain with all its subdomains (*.example.com, https unless http:// is written; never a public suffix like *.com), or * for every site. Domain and all-sites grants never cover vault, cookies, storage or state tools, which need an exact origin",
        schema: object_schema(
            json!({
                "origin": {
                    "type": "string",
                    "description": "https://host[:port], *.example.com, http://*.example.com:8080, or * (all sites)",
                },
                "scopes": { "type": "array", "items": { "type": "string", "enum": ["read", "interact", "eval"] }, "minItems": 1 },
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
        name: AWAIT_APPROVAL_TOOL.into(),
        op: "await",
        description: "Wait until the desktop user resolves an approval",
        schema: object_schema(
            json!({ "approval_id": { "type": "string" } }),
            &["approval_id"],
        ),
    });
    // Every registered MCP tool accepts an optional `host` parameter (never required) to target
    // a paired machine by host id, display label, or machine id. `browser_list` additionally
    // accepts `host: "all"` to list every online machine's non-private tabs.
    for tool in &mut tools {
        if let Some(properties) = tool
            .schema
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            let description = if tool.name == "browser_list" {
                "Optional target paired host id, display label, machine id, or \"all\" to list non-private tabs across every online machine"
            } else {
                "Optional target paired host id, display label, or machine id (omit for local or --host default)"
            };
            properties.insert(
                "host".to_string(),
                json!({
                    "type": "string",
                    "description": description,
                }),
            );
        }
    }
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
        Err(error) => {
            // A typed automation limit names its token in the text too, not only in the details.
            let message = AutomationLimit::annotate(error.message.clone(), error.details.as_ref());
            json!({
                "content": [{ "type": "text", "text": format!("{}: {message}", error.code) }],
                "structuredContent": error,
                "isError": true,
            })
        }
    }
}

fn initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = requested
        .filter(|version| PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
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
    let Some(name) = params
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
    else {
        return rpc_error(id, INVALID_PARAMS, "tools/call needs a tool name", None);
    };
    let Some(tool) = tools().into_iter().find(|tool| tool.name == name) else {
        return rpc_error(
            id,
            INVALID_PARAMS,
            "unknown tool",
            Some(json!({ "name": name })),
        );
    };
    let arguments = match params.and_then(|params| params.get("arguments")) {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return rpc_error(id, INVALID_PARAMS, "tool arguments must be an object", None),
    };
    let explicit_host = match arguments.get("host") {
        None | Some(Value::Null) => None,
        Some(Value::String(host)) => {
            let trimmed = host.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => {
            return rpc_error(id, INVALID_PARAMS, "`host` must be a string", None);
        }
    };
    let effective_host = match explicit_host.as_deref() {
        Some("local") => None,
        Some(other) => Some(other),
        None => transport.default_host(),
    };
    if tool.op == "list" && effective_host == Some("all") {
        let outcome = transport.list_all_hosts().await;
        return result(id, tool_result(outcome));
    }
    let outcome = match pipe::translate(tool.op, &arguments) {
        Ok(call) => pipe::execute_on_host(transport, explicit_host.as_deref(), call).await,
        Err(error) => Err(error),
    };
    if tool.op == "screenshot" {
        let is_remote = effective_host.is_some();
        return result(id, screenshot_result(outcome, is_remote).await);
    }
    result(id, tool_result(outcome))
}

/// Longest edge and pixel count of a screenshot returned inline.
const MAX_IMAGE_EDGE: u32 = 2048;
const MAX_IMAGE_PIXELS: u64 = 4_000_000;

/// An inlined screenshot: base64 PNG plus the captured and the inlined size.
struct InlinePng {
    data: String,
    width: u32,
    height: u32,
    original_width: u32,
    original_height: u32,
}

/// The saved PNG, scaled down to the inline limits and base64 encoded.
fn inline_png(path: &str) -> Result<InlinePng, String> {
    use base64::Engine as _;
    let image =
        image::open(path).map_err(|error| format!("cannot read screenshot {path}: {error}"))?;
    let (width, height) = (image.width().max(1), image.height().max(1));
    let edge = f64::from(MAX_IMAGE_EDGE) / f64::from(width.max(height));
    let area = (MAX_IMAGE_PIXELS as f64 / (f64::from(width) * f64::from(height))).sqrt();
    let scale = edge.min(area).min(1.0);
    let image = if scale < 1.0 {
        let fit = |side: u32| ((f64::from(side) * scale).floor() as u32).max(1);
        image.resize_exact(
            fit(width),
            fit(height),
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .map_err(|error| format!("cannot encode screenshot: {error}"))?;
    Ok(InlinePng {
        data: base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()),
        width: image.width(),
        height: image.height(),
        original_width: width,
        original_height: height,
    })
}

/// A screenshot tool result: the saved path and image metadata as text and structured content,
/// plus the image itself. The capture is always written to a file first (the controller's
/// agent screenshot folder, or a path a file capability approved) and then inlined.
async fn screenshot_result(outcome: Result<Value, CallError>, is_remote: bool) -> Value {
    let Ok(value) = &outcome else {
        return tool_result(outcome);
    };
    let Some(path) = value
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return tool_result(outcome);
    };
    let encoded = ferryx_foundation::task::spawn_blocking(move || inline_png(&path))
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    match encoded {
        Ok(png) => {
            let mut value = value.clone();
            value["image"] = json!({
                "mimeType": "image/png",
                "width": png.width,
                "height": png.height,
                "originalWidth": png.original_width,
                "originalHeight": png.original_height,
            });
            let mut answer = tool_result(Ok(value));
            if let Some(content) = answer["content"].as_array_mut() {
                content.push(json!({ "type": "image", "data": png.data, "mimeType": "image/png" }));
            }
            answer
        }
        Err(_) if is_remote => {
            // The screenshot file was written on the remote machine's filesystem and cannot
            // be opened locally; return the saved remote path cleanly.
            tool_result(Ok(value.clone()))
        }
        Err(message) => tool_result(Err(CallError {
            code: "BROWSER_SCREENSHOT_UNREADABLE".into(),
            message,
            details: Some(value.clone()),
        })),
    }
}

/// Answers one JSON-RPC message; notifications get no response.
pub(crate) async fn handle<T: Transport>(
    transport: &T,
    frame: Result<Value, FrameError>,
) -> Option<Value> {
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
            return Some(rpc_error(
                Value::Null,
                code,
                message,
                Some(json!({ "code": error.code() })),
            ));
        }
    };
    let Value::Object(message) = message else {
        return Some(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request",
            None,
        ));
    };
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str);
    let (Some(method), true) = (
        method,
        message.get("jsonrpc").and_then(Value::as_str) == Some("2.0"),
    ) else {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "Invalid Request",
            None,
        ));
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

/// Whether a message is a `browser_await_approval` call: it waits on the desktop user (up to
/// the approval lifetime) and touches no tab, so it must not hold up the calls behind it.
fn waits_for_approval(frame: &Result<Value, FrameError>) -> bool {
    let Ok(message) = frame else {
        return false;
    };
    message.get("method").and_then(Value::as_str) == Some("tools/call")
        && message.pointer("/params/name").and_then(Value::as_str) == Some(AWAIT_APPROVAL_TOOL)
}

/// Runs the server over any reader/writer pair until EOF.
///
/// Calls are answered one at a time in request order, so a client that pipelines a lease and
/// the act behind it keeps that order. An approval wait is the exception: it runs beside the
/// other calls and its answer is written when the desktop user resolves it, so the session
/// keeps serving (`ping`, `browser_list`, the next tool call) meanwhile. Waits still open at
/// EOF are answered before the server returns.
pub(crate) async fn run<T, R, W>(
    transport: &T,
    reader: R,
    mut writer: W,
    max: usize,
) -> std::io::Result<()>
where
    T: Transport,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use futures_util::stream::{FuturesUnordered, StreamExt as _};

    let mut frames = std::pin::pin!(pipe::frames(reader, max));
    let mut waits = FuturesUnordered::new();
    loop {
        let frame = tokio::select! {
            frame = frames.next() => frame,
            Some(response) = waits.next(), if !waits.is_empty() => {
                write_answer(&mut writer, response).await?;
                continue;
            }
        };
        let Some(frame) = frame else { break };
        let frame = frame?;
        if waits_for_approval(&frame) {
            waits.push(handle(transport, frame));
            continue;
        }
        let mut call = std::pin::pin!(handle(transport, frame));
        let response = loop {
            tokio::select! {
                response = &mut call => break response,
                Some(resolved) = waits.next(), if !waits.is_empty() => {
                    write_answer(&mut writer, resolved).await?;
                }
            }
        };
        write_answer(&mut writer, response).await?;
    }
    while let Some(response) = waits.next().await {
        write_answer(&mut writer, response).await?;
    }
    Ok(())
}

async fn write_answer<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: Option<Value>,
) -> std::io::Result<()> {
    match response {
        Some(response) => pipe::write_response(writer, &response).await,
        None => Ok(()),
    }
}

/// `ferryx browser mcp`: serves stdin/stdout as the selected controller.
pub async fn run_stdio(controller: Option<String>) -> Result<(), String> {
    run_stdio_with_host(controller, None).await
}

/// `ferryx browser mcp --host <id>`: serves stdin/stdout targeting `host` by default when given.
pub async fn run_stdio_with_host(
    controller: Option<String>,
    host: Option<String>,
) -> Result<(), String> {
    let transport = pipe::SocketTransport::with_host(controller, host);
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    run(&transport, stdin, tokio::io::stdout(), MAX_FRAME_BYTES)
        .await
        .map_err(|error| format!("browser MCP server I/O failed: {error}"))
}

#[cfg(all(test, feature = "desktop"))]
mod tests {
    use super::*;
    use crate::browser::agent::pipe::tests::FakeTransport;
    use crate::browser::agent::wire::AgentRequest;

    #[test]
    fn an_engine_gap_refusal_names_its_code_and_typed_reason() {
        let refused = tool_result(Err(CallError {
            code: "UNSUPPORTED".into(),
            message: "Unsupported: this tool needs a Chromium engine tab".into(),
            details: Some(json!({ "reason": "system_webview" })),
        }));
        // A refusal is never reported as a success.
        assert_eq!(refused["isError"], true);
        assert_eq!(
            refused["content"][0]["text"],
            "UNSUPPORTED: Unsupported: this tool needs a Chromium engine tab (reason: system_webview)"
        );
        assert_eq!(
            refused["structuredContent"]["details"]["reason"],
            "system_webview"
        );
    }
    async fn exchange(transport: &impl Transport, message: Value) -> Value {
        handle(transport, Ok(message))
            .await
            .expect("a request gets a response")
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
        assert_eq!(
            exchange(&fake, unknown).await["result"]["protocolVersion"],
            PROTOCOL_VERSIONS[0]
        );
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
        let response = exchange(
            &fake,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await;
        let tools = response["result"]["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            names.len(),
            "tool names are unique: {names:?}"
        );
        assert!(names
            .iter()
            .all(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '_')));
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
            "browser_screenshot",
            "browser_identify",
            "browser_cookies_write",
            "browser_storage_write",
            "browser_dialog_policy",
            "browser_download_start",
            "browser_download_cancel",
            "browser_highlight",
            "browser_wait_function",
            "browser_state_export",
            "browser_state_import",
            "browser_extensions_read",
            "browser_tab_new",
            "browser_eval",
            "browser_read",
            "browser_lease",
            "browser_lease_release",
            "browser_open",
            "browser_close",
        ] {
            assert!(
                names.contains(&expected),
                "{expected} is advertised: {names:?}"
            );
        }
        assert!(tools
            .iter()
            .all(|tool| tool["inputSchema"]["type"] == "object"));
    }

    /// Sample arguments that satisfy each advertised tool's schema.
    fn sample_arguments(name: &str) -> Value {
        match name {
            "browser_list"
            | "browser_download_list"
            | "browser_identify"
            | "browser_extensions_read"
            | "browser_tab_new" => json!({}),
            "browser_open" => json!({ "url": "https://a.test/" }),
            "browser_snapshot" => json!({ "tab_id": "t1", "mode": "text", "max_chars": 10 }),
            "browser_act" => {
                json!({ "tab_id": "t1", "generation": 1, "action": { "kind": "click", "ref": "e1" } })
            }
            "browser_navigate" => json!({ "tab_id": "t1", "url": "https://a.test/" }),
            "browser_wait" => json!({ "tab_id": "t1", "condition": { "text": "done" } }),
            "browser_eval" => json!({ "tab_id": "t1", "script": "1" }),
            "browser_upload" => {
                json!({ "tab_id": "t1", "path": "/tmp/f.txt", "ref": "e1", "generation": 1 })
            }
            "browser_native_input" => {
                json!({ "tab_id": "t1", "action": { "kind": "key", "key": "Enter" } })
            }
            "browser_console" => json!({ "tab_id": "t1", "errors_only": true }),
            "browser_storage_read" => json!({ "tab_id": "t1", "kind": "session" }),
            "browser_dialog_respond" => json!({ "tab_id": "t1", "action": "accept" }),
            "browser_cookies_write" => {
                json!({ "tab_id": "t1", "action": "set", "name": "n", "value": "v" })
            }
            "browser_storage_write" => {
                json!({ "tab_id": "t1", "action": "set", "key": "k", "value": "v" })
            }
            "browser_dialog_policy" => json!({ "tab_id": "t1", "policy": "auto-dismiss" }),
            "browser_download_start" => {
                json!({ "tab_id": "t1", "url": "https://a.test/f", "path": "/tmp/f" })
            }
            "browser_download_cancel" => json!({ "id": "d1" }),
            "browser_highlight" => json!({ "tab_id": "t1", "selector": "h1" }),
            "browser_wait_function" => {
                json!({ "tab_id": "t1", "script": "window.ready", "timeout_ms": 500 })
            }
            "browser_state_export" | "browser_state_import" => {
                json!({ "tab_id": "t1", "path": "/tmp/state.json" })
            }
            "browser_request_grant" => json!({ "origin": "*.example.com", "scopes": ["read"] }),
            "browser_request_capability" => json!({ "tool": "browser_focus" }),
            "browser_await_approval" => json!({ "approval_id": "a1" }),
            "browser_network_body" => json!({ "tab_id": "t1", "request_id": "9.4" }),
            "browser_viewport_set" => json!({ "tab_id": "t1", "width": 390, "height": 844 }),
            "browser_lease_release" => json!({ "tab_id": "t1", "lease_epoch": 1 }),
            _ => json!({ "tab_id": "t1" }),
        }
    }

    /// Every advertised catalog tool translates, through the pipe, to a CLI request the app
    /// classifies as that same catalog tool, so MCP can never reach a tool under another name.
    #[test]
    fn every_catalog_tool_translates_to_a_request_classified_as_itself() {
        use crate::browser::agent::classify_cli;
        use crate::browser::agent::pipe::Call;
        for tool in tools() {
            let arguments = sample_arguments(&tool.name);
            let call = pipe::translate(tool.op, arguments.as_object().expect("object"))
                .unwrap_or_else(|error| panic!("{}: {error:?}", tool.name));
            let expected = ToolId::ALL
                .iter()
                .find(|id| id.as_str().replace('.', "_") == tool.name);
            match call {
                Call::Browser(request) => {
                    let classified = classify_cli(&request)
                        .unwrap_or_else(|error| panic!("{}: {error}", tool.name))
                        .tool;
                    let expected = match tool.name.as_str() {
                        "browser_tab_new" => ToolId::Open,
                        "browser_lease_release" => ToolId::TabLease,
                        _ => *expected
                            .unwrap_or_else(|| panic!("{} names a catalog tool", tool.name)),
                    };
                    assert_eq!(classified, expected, "{}", tool.name);
                }
                Call::TabState(_) => assert_eq!(tool.name, "browser_get_state"),
                Call::Screenshot { .. } => assert_eq!(tool.name, "browser_screenshot"),
                Call::Agent(_) => assert!(expected.is_none(), "{} is a controller tool", tool.name),
            }
        }
    }

    #[test]
    fn new_tools_translate_to_the_cli_requests_the_cli_sends() {
        use crate::browser::agent::pipe::Call;
        use crate::browser::model::BrowserWaitCondition;
        use crate::ipc::browser_cli::BrowserCliRequest as R;
        let translate =
            |op: &str, args: Value| pipe::translate(op, args.as_object().expect("object"));
        assert_eq!(
            translate(
                "cookies_write",
                json!({ "tab_id": "t1", "action": "clear", "name": "sid" })
            ),
            Ok(Call::Browser(R::Cookies {
                browser_id: "t1".into(),
                action: "clear".into(),
                name: Some("sid".into()),
                value: None,
                domain: None,
                path: None,
            }))
        );
        assert_eq!(
            translate(
                "storage_write",
                json!({ "tab_id": "t1", "kind": "session", "action": "clear", "all": true })
            ),
            Ok(Call::Browser(R::Storage {
                browser_id: "t1".into(),
                kind: "session".into(),
                action: "clear".into(),
                key: None,
                value: None,
                clear_all: Some(true),
                url: None,
                domain: None,
            }))
        );
        assert_eq!(
            translate(
                "wait_function",
                json!({ "tab_id": "t1", "script": "ok()", "timeout_ms": 900 })
            ),
            Ok(Call::Browser(R::Wait {
                browser_id: "t1".into(),
                condition: BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Function {
                        script: "ok()".into()
                    }),
                    timeout_ms: 900,
                },
            }))
        );
        assert_eq!(
            translate(
                "state_export",
                json!({ "tab_id": "t1", "path": "/tmp/s.json" })
            ),
            Ok(Call::Browser(R::StateSave {
                browser_id: "t1".into(),
                out_path: "/tmp/s.json".into()
            }))
        );
        assert_eq!(
            translate(
                "download_start",
                json!({ "tab_id": "t1", "url": "https://a.test/f", "path": "/tmp/f" })
            ),
            Ok(Call::Browser(R::Download {
                browser_id: Some("t1".into()),
                url: Some("https://a.test/f".into()),
                path: Some("/tmp/f".into()),
                id: None,
                action: "start".into(),
            }))
        );
        assert_eq!(
            translate("tab_activate", json!({ "index": 2 })),
            Ok(Call::Browser(R::TabSwitch {
                browser_id: None,
                index: Some(2)
            }))
        );
        assert_eq!(
            translate("close", json!({ "index": 0 })),
            Ok(Call::Browser(R::TabClose {
                browser_id: None,
                index: Some(0)
            }))
        );
        assert_eq!(
            translate("close", json!({ "tab_id": "t1" })),
            Ok(Call::Browser(R::Close {
                browser_id: "t1".into()
            }))
        );
        assert_eq!(
            translate("tab_new", json!({})),
            Ok(Call::Browser(R::TabNew {
                url: None,
                workspace_id: None,
                worktree_path: None
            }))
        );
        // Malformed arguments are refused before anything is sent.
        for (op, args) in [
            (
                "cookies_write",
                json!({ "tab_id": "t1", "action": "set", "name": "n" }),
            ),
            (
                "cookies_write",
                json!({ "tab_id": "t1", "action": "list", "name": "n" }),
            ),
            (
                "storage_write",
                json!({ "tab_id": "t1", "action": "clear", "key": "k", "all": true }),
            ),
            (
                "storage_write",
                json!({ "tab_id": "t1", "action": "clear" }),
            ),
            (
                "storage_write",
                json!({ "tab_id": "t1", "kind": "cookie", "action": "set", "key": "k", "value": "v" }),
            ),
            (
                "dialog_policy",
                json!({ "tab_id": "t1", "policy": "accept-everything" }),
            ),
            ("download_cancel", json!({})),
            (
                "wait_function",
                json!({ "tab_id": "t1", "script": "x", "timeout_ms": -1 }),
            ),
            ("state_import", json!({ "tab_id": "t1" })),
            ("close", json!({})),
            ("close", json!({ "tab_id": "t1", "index": 1 })),
            ("tab_activate", json!({ "index": -1 })),
        ] {
            let error = translate(op, args.clone()).expect_err("refused");
            assert_eq!(error.code, "BROWSER_CLI_REQUEST_INVALID", "{op} {args}");
        }
    }

    #[tokio::test]
    async fn request_grant_accepts_domain_and_all_sites_forms() {
        let fake = FakeTransport::default();
        for origin in ["*.example.com", "*", "https://docs.example.com"] {
            let pending = exchange(
                &fake,
                call(
                    1,
                    "browser_request_grant",
                    json!({ "origin": origin, "scopes": ["read", "eval"] }),
                ),
            )
            .await;
            assert_eq!(pending["result"]["isError"], false, "{pending}");
        }
        let seen = fake.agent_seen.borrow();
        assert_eq!(
            seen[1],
            AgentRequest::Grant {
                origin: Some("*".into()),
                scopes: vec![
                    crate::browser::agent::GrantScope::Read,
                    crate::browser::agent::GrantScope::Eval
                ],
                tool: None,
                path: None,
            }
        );
        let listed = list_tools();
        let grant = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "browser_request_grant")
            .unwrap();
        assert!(grant["description"]
            .as_str()
            .unwrap()
            .contains("*.example.com"));
    }

    #[tokio::test]
    async fn tool_calls_run_the_cli_request_and_report_refusals_as_tool_errors() {
        let fake = FakeTransport::default();
        let listed = exchange(&fake, call(1, "browser_list", json!({}))).await;
        assert_eq!(listed["result"]["isError"], false);
        assert_eq!(listed["result"]["structuredContent"]["type"], "list");
        let refused = exchange(
            &fake,
            call(2, "browser_snapshot", json!({ "tab_id": "t1" })),
        )
        .await;
        assert_eq!(refused["result"]["isError"], true);
        assert_eq!(
            refused["result"]["structuredContent"]["code"],
            "BROWSER_FORBIDDEN"
        );
        let invalid = exchange(&fake, call(3, "browser_snapshot", json!({}))).await;
        assert_eq!(invalid["result"]["isError"], true);
        assert_eq!(fake.seen.borrow().len(), 2, "an invalid call is not sent");
    }

    #[tokio::test]
    async fn read_and_lease_calls_reach_the_cli_and_a_busy_lease_is_a_typed_error() {
        use crate::ipc::browser_cli::{BrowserCliRequest as R, BrowserReadFormat};
        let fake = FakeTransport::default();
        let arguments = json!({ "tab_id": "t1", "format": "markdown", "max_chars": 500 });
        let read = exchange(&fake, call(1, "browser_read", arguments)).await;
        let content = &read["result"]["structuredContent"];
        assert_eq!(read["result"]["isError"], false, "{read}");
        assert_eq!(content["type"], "readContent");
        assert_eq!(content["format"], "markdown");

        // A lease another controller holds is an error carrying the app's code, never a success.
        let lease = call(2, "browser_lease", json!({ "tab_id": "t1" }));
        let busy = exchange(&fake, lease).await["result"].clone();
        assert_eq!(busy["isError"], true, "{busy}");
        assert_eq!(busy["structuredContent"]["code"], "BROWSER_DRIVER_BUSY");
        let text = busy["content"][0]["text"].as_str().unwrap_or_default();
        assert!(text.starts_with("BROWSER_DRIVER_BUSY: "), "{text}");
        let arguments = json!({ "tab_id": "t1", "lease_epoch": 4 });
        let release = call(3, "browser_lease_release", arguments);
        let released = exchange(&fake, release).await;
        assert_eq!(released["result"]["isError"], true, "{released}");

        // Malformed read and lease arguments are refused before anything is sent.
        for (id, name, arguments) in [
            (4, "browser_read", json!({ "format": "pdf", "tab_id": "t" })),
            (5, "browser_read", json!({ "max_chars": -1, "tab_id": "t" })),
            (6, "browser_lease", json!({})),
            (
                7,
                "browser_lease_release",
                json!({ "lease_epoch": "old", "tab_id": "t" }),
            ),
        ] {
            let refused = exchange(&fake, call(id, name, arguments)).await;
            assert_eq!(
                refused["result"]["structuredContent"]["code"], "BROWSER_CLI_REQUEST_INVALID",
                "{name}: {refused}"
            );
        }
        assert_eq!(
            *fake.seen.borrow(),
            vec![
                R::Read {
                    browser_id: "t1".into(),
                    format: Some(BrowserReadFormat::Markdown),
                    max_chars: Some(500),
                },
                R::TabLease {
                    browser_id: "t1".into(),
                    action: "acquire".into(),
                    lease_epoch: None,
                },
                R::TabLease {
                    browser_id: "t1".into(),
                    action: "release".into(),
                    lease_epoch: Some(4),
                },
            ]
        );
    }

    #[tokio::test]
    async fn screenshot_returns_a_capped_png_image_block() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = FakeTransport::default();
        *fake.screenshot_dir.borrow_mut() = Some(dir.path().to_path_buf());
        let shot = exchange(
            &fake,
            call(1, "browser_screenshot", json!({ "tab_id": "t1" })),
        )
        .await;
        assert_eq!(shot["result"]["isError"], false, "{shot}");
        let content = shot["result"]["content"].as_array().expect("content");
        let image = content
            .iter()
            .find(|block| block["type"] == "image")
            .expect("image block");
        assert_eq!(image["mimeType"], "image/png");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image["data"].as_str().expect("base64 data"))
            .expect("valid base64");
        let decoded = image::load_from_memory(&bytes).expect("a PNG");
        // 3000x1000 is scaled to the 2048 px edge (and stays under 4 MP).
        assert_eq!((decoded.width(), decoded.height()), (2048, 682));
        let metadata = &shot["result"]["structuredContent"]["image"];
        assert_eq!(metadata["mimeType"], "image/png");
        assert_eq!(
            (metadata["width"].as_u64(), metadata["height"].as_u64()),
            (Some(2048), Some(682))
        );
        assert_eq!(
            (
                metadata["originalWidth"].as_u64(),
                metadata["originalHeight"].as_u64()
            ),
            (Some(3000), Some(1000))
        );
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
            call(
                1,
                "browser_request_capability",
                json!({ "tool": "browser_screenshot", "path": "/tmp/s.png" }),
            ),
        )
        .await;
        assert_eq!(
            pending["result"]["structuredContent"]["approvalId"], "a1",
            "{pending}"
        );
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
        let unknown_method = exchange(
            &fake,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }),
        )
        .await;
        assert_eq!(unknown_method["error"]["code"], METHOD_NOT_FOUND);
        let not_rpc = exchange(&fake, json!({ "id": 3, "method": "ping" })).await;
        assert_eq!(not_rpc["error"]["code"], INVALID_REQUEST);
        let malformed = handle(&fake, Err(FrameError::Malformed("eof".into())))
            .await
            .expect("answered");
        assert_eq!(malformed["id"], Value::Null);
        assert_eq!(malformed["error"]["code"], PARSE_ERROR);
        let oversized = handle(&fake, Err(FrameError::TooLarge { max: 1 }))
            .await
            .expect("answered");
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
        run(&fake, input.as_bytes(), &mut output, MAX_FRAME_BYTES)
            .await
            .expect("server runs to EOF");
        let ids: Vec<Value> = String::from_utf8(output)
            .expect("utf-8 output")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON line")["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(1), json!(2), json!(3)]);
    }

    /// Grants answer `pending`; an approval wait holds until the test resolves it.
    #[derive(Default)]
    struct ApprovalGate {
        fake: FakeTransport,
        resolved: tokio::sync::Notify,
    }

    impl Transport for ApprovalGate {
        async fn browser(
            &self,
            request: crate::ipc::browser_cli::BrowserCliRequest,
        ) -> Result<crate::ipc::browser_cli::BrowserCliResponse, String> {
            self.fake.browser(request).await
        }

        async fn agent(
            &self,
            request: AgentRequest,
        ) -> Result<crate::browser::agent::wire::AgentResponse, String> {
            use crate::browser::agent::wire::AgentResponse;
            Ok(match request {
                AgentRequest::Await { .. } => {
                    self.resolved.notified().await;
                    AgentResponse::Resolved {
                        resolution: "approveOnce".into(),
                    }
                }
                _ => AgentResponse::Pending {
                    approval_id: "a1".into(),
                },
            })
        }

        fn screenshot_path(&self) -> Result<String, String> {
            self.fake.screenshot_path()
        }
    }

    async fn send_line<W: tokio::io::AsyncWrite + Unpin>(stdin: &mut W, message: Value) {
        use tokio::io::AsyncWriteExt as _;
        let mut line = message.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .expect("request written");
    }

    /// The next answer line, or None at EOF; a session that stops answering fails the test.
    async fn next_answer<R: tokio::io::AsyncBufRead + Unpin>(
        stdout: &mut tokio::io::Lines<R>,
    ) -> Option<Value> {
        tokio::time::timeout(std::time::Duration::from_secs(5), stdout.next_line())
            .await
            .expect("the session answers")
            .expect("output readable")
            .map(|line| serde_json::from_str::<Value>(&line).expect("JSON line"))
    }

    #[tokio::test]
    async fn an_approval_wait_leaves_the_session_serving_and_answers_when_resolved() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let gate = ApprovalGate::default();
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let serve = run(
            &gate,
            tokio::io::BufReader::new(server_read),
            server_write,
            MAX_FRAME_BYTES,
        );
        let drive = async {
            let (client_read, mut stdin) = tokio::io::split(client);
            let mut stdout = tokio::io::BufReader::new(client_read).lines();

            let grant = json!({ "origin": "https://a.test", "scopes": ["read"] });
            send_line(&mut stdin, call(1, "browser_request_grant", grant)).await;
            let pending = next_answer(&mut stdout).await.expect("grant answered");
            assert_eq!(pending["result"]["structuredContent"]["type"], "pending");

            let wait = call(2, "browser_await_approval", json!({ "approval_id": "a1" }));
            send_line(&mut stdin, wait).await;
            send_line(
                &mut stdin,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
            )
            .await;
            send_line(&mut stdin, call(4, "browser_list", json!({}))).await;
            // The approval is still open: the calls sent after the wait are answered first.
            assert_eq!(
                next_answer(&mut stdout).await.expect("ping answered")["id"],
                3
            );
            assert_eq!(
                next_answer(&mut stdout).await.expect("list answered")["id"],
                4
            );

            gate.resolved.notify_one();
            let resolved = next_answer(&mut stdout).await.expect("wait answered");
            assert_eq!(resolved["id"], 2);
            assert_eq!(
                resolved["result"]["structuredContent"]["resolution"],
                "approveOnce"
            );

            // After the approval completed, the same session keeps serving.
            send_line(&mut stdin, call(5, "browser_list", json!({}))).await;
            let listed = next_answer(&mut stdout)
                .await
                .expect("list answered after the approval");
            assert_eq!(listed["id"], 5);
            assert_eq!(listed["result"]["isError"], false);

            stdin.shutdown().await.expect("stdin closed");
            assert_eq!(next_answer(&mut stdout).await, None, "EOF ends the session");
        };
        let (served, ()) = tokio::join!(serve, drive);
        served.expect("server runs to EOF");
    }

    #[tokio::test]
    async fn an_approval_wait_open_at_eof_is_answered_before_the_server_returns() {
        let gate = ApprovalGate::default();
        gate.resolved.notify_one();
        let wait = call(1, "browser_await_approval", json!({ "approval_id": "a1" }));
        let input = format!("{wait}\n");
        let mut output = Vec::new();
        run(&gate, input.as_bytes(), &mut output, MAX_FRAME_BYTES)
            .await
            .expect("server runs to EOF");
        let answer: Value = serde_json::from_slice(&output).expect("one JSON line");
        assert_eq!(answer["id"], 1);
        assert_eq!(answer["result"]["structuredContent"]["type"], "resolved");
    }

    /// The MCP adapter against the real browser CLI server: calls are admitted by the same
    /// controller authority as `ferryx browser <cmd>`, and a revoked controller is refused.
    #[cfg(all(
        feature = "desktop",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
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
            async fn browser(
                &self,
                request: BrowserCliRequest,
            ) -> Result<BrowserCliResponse, String> {
                crate::ipc::browser_cli::send_browser_cli_request_for_test(
                    request,
                    &self.endpoint,
                    self.auth.clone(),
                )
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
            let pairing = state
                .request_pairing(id, "mcp-policy", SECRET, now)
                .expect("pairing request");
            state
                .resolve(pairing, ApprovalResolution::ApproveOnce, now)
                .expect("pairing approved");
            id
        }

        fn grant(state: &mut AuthorityState, id: ControllerId, scopes: &[GrantScope]) {
            let now = Instant::now();
            let pending = state
                .request_origin_grant(id, ORIGIN, scopes, now)
                .expect("grant request");
            state
                .resolve(pending, ApprovalResolution::ApproveOnce, now)
                .expect("grant approved");
        }

        fn tool_code(response: &Value) -> Option<&str> {
            response["result"]["structuredContent"]["code"].as_str()
        }

        /// Eval and read are refused with the typed code until the origin grants them, a read
        /// grant does not cover eval, and an explicit lease is claimed, fenced and released
        /// through the same CLI authority.
        #[tokio::test]
        async fn mcp_eval_and_read_need_their_origin_grant_and_a_lease_round_trips() {
            let app = tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let manager = Arc::new(BrowserManager::new());
            let session = manager
                .register_session(CreateBrowserRequest {
                    browser_id: None,
                    workspace_id: Some("mcp-read-lease".into()),
                    worktree_path: None,
                    url: format!("{ORIGIN}/article"),
                    profile: Some(BrowserProfileId::Default),
                    zoom_factor: None,
                    bounds: None,
                    visible: Some(true),
                })
                .expect("register session");
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let endpoint = temp_dir.path().join("browser.sock");
            crate::ipc::browser_cli::start_browser_cli_server_for_test(
                app.handle().clone(),
                Arc::clone(&manager),
                &endpoint,
            )
            .expect("start browser CLI server");
            let id = with_state_for_test(pair);
            let controller = ServerTransport {
                endpoint,
                auth: Some(ControllerAuth {
                    id: id.to_string(),
                    secret: SECRET.into(),
                }),
            };
            let tab = session.browser_id;
            let eval = || call(1, "browser_eval", json!({ "tab_id": tab, "script": "1" }));
            let read = || call(2, "browser_read", json!({ "tab_id": tab }));
            let forbidden = Some("BROWSER_FORBIDDEN");

            // Ungranted: eval and read are refused by the authority, not reported as success.
            for request in [eval(), read()] {
                let refused = exchange(&controller, request).await;
                assert_eq!(refused["result"]["isError"], true, "{refused}");
                assert_eq!(tool_code(&refused), forbidden, "{refused}");
            }

            // A read grant admits read (it then runs at the page) but never eval.
            with_state_for_test(|state| grant(state, id, &[GrantScope::Read]));
            let admitted = exchange(&controller, read()).await;
            for refusal in ["BROWSER_FORBIDDEN", "BROWSER_CONTROLLER_REVOKED"] {
                assert_ne!(tool_code(&admitted), Some(refusal), "{admitted}");
            }
            let still_refused = exchange(&controller, eval()).await;
            assert_eq!(tool_code(&still_refused), forbidden, "{still_refused}");

            // The explicit lease: claim answers the epoch, release with it ends the lease, and
            // a second release is the typed stale-lease refusal rather than a fabricated success.
            let lease = call(3, "browser_lease", json!({ "tab_id": tab }));
            let leased = exchange(&controller, lease).await;
            assert_eq!(leased["result"]["isError"], false, "{leased}");
            let content = &leased["result"]["structuredContent"];
            assert_eq!(content["type"], "tabLeaseAcquired", "{leased}");
            assert_eq!(content["browserId"], json!(tab), "{leased}");
            let epoch = content["leaseEpoch"].as_u64().expect("lease epoch");
            let arguments = json!({ "tab_id": tab, "lease_epoch": epoch });
            let release = || call(4, "browser_lease_release", arguments.clone());
            let released = exchange(&controller, release()).await;
            let content = &released["result"]["structuredContent"];
            assert_eq!(released["result"]["isError"], false, "{released}");
            assert_eq!(content["type"], "tabLeaseReleased", "{released}");
            let again = exchange(&controller, release()).await;
            assert_eq!(again["result"]["isError"], true, "{again}");
            let stale = Some("BROWSER_STALE_LEASE");
            assert_eq!(tool_code(&again), stale, "{again}");
        }

        fn suspended_tab(browser_id: &str) -> crate::browser::SuspendedBrowser {
            crate::browser::SuspendedBrowser {
                browser_id: browser_id.into(),
                url: format!("{ORIGIN}/restored"),
                title: Some("Restored".into()),
                workspace_id: Some("mcp-restored".into()),
                worktree_path: None,
                profile: Some(BrowserProfileId::Default),
                zoom_factor: None,
            }
        }

        fn listed_tab(response: &Value, browser_id: &str) -> Vec<Value> {
            response["result"]["structuredContent"]["sessions"]
                .as_array()
                .expect("sessions")
                .iter()
                .filter(|session| session["browserId"] == browser_id)
                .cloned()
                .collect()
        }

        /// A tab the app restored without a session (off screen at launch, or unloaded) is
        /// listed with `suspended`, and a lease on it goes to restoring its session rather than
        /// answering that the tab does not exist. This mock app has no host window, so the
        /// create fails: the lease is given back and the tab stays listed as suspended.
        #[tokio::test]
        async fn mcp_lists_a_suspended_tab_and_a_lease_tries_to_restore_it() {
            let app = tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let manager = Arc::new(BrowserManager::new());
            let tab = "restored-tab-45";
            manager.set_suspended(vec![suspended_tab(tab)]);
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let endpoint = temp_dir.path().join("browser.sock");
            crate::ipc::browser_cli::start_browser_cli_server_for_test(
                app.handle().clone(),
                Arc::clone(&manager),
                &endpoint,
            )
            .expect("start browser CLI server");
            let controller = |id: ControllerId| ServerTransport {
                endpoint: endpoint.clone(),
                auth: Some(ControllerAuth {
                    id: id.to_string(),
                    secret: SECRET.into(),
                }),
            };
            let first = with_state_for_test(pair);
            let second = with_state_for_test(pair);
            with_state_for_test(|state| {
                grant(state, first, &[GrantScope::Read]);
                grant(state, second, &[GrantScope::Read]);
            });

            let listed = exchange(&controller(first), call(1, "browser_list", json!({}))).await;
            let entries = listed_tab(&listed, tab);
            assert_eq!(entries.len(), 1, "{listed}");
            assert_eq!(entries[0]["suspended"], true, "{listed}");
            assert_eq!(entries[0]["url"], json!(format!("{ORIGIN}/restored")));

            for id in [first, second] {
                let lease = call(2, "browser_lease", json!({ "tab_id": tab }));
                let leased = exchange(&controller(id), lease).await;
                assert_eq!(leased["result"]["isError"], true, "{leased}");
                // Not BROWSER_DRIVER_BUSY for the second controller: the first gave it back.
                assert_eq!(
                    tool_code(&leased),
                    Some("BROWSER_CREATE_FAILED"),
                    "{leased}"
                );
            }
            assert!(manager.get_state(tab).is_err(), "no session was left");
            let relisted = exchange(&controller(first), call(3, "browser_list", json!({}))).await;
            assert_eq!(
                listed_tab(&relisted, tab)[0]["suspended"],
                true,
                "{relisted}"
            );
        }

        /// The lease claims the tab first, creates its session hidden on its own id with its
        /// URL and workspace, and answers the claimed lease; the tab is then listed as live.
        #[tokio::test]
        async fn a_lease_restores_a_suspended_tab_on_its_own_id() {
            use crate::browser::agent::service::ADMITTED_CONTROLLER;
            use crate::ipc::browser_cli::lease_suspended_tab;

            let app = tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let manager = Arc::new(BrowserManager::new());
            let tab = "restored-tab-45-live";
            manager.set_suspended(vec![suspended_tab(tab)]);
            let id = with_state_for_test(pair);
            let created = std::sync::Mutex::new(None);
            let create = |request: CreateBrowserRequest| {
                *created.lock().expect("created") = Some(request.clone());
                let registered = manager.register_session(request).map_err(Into::into);
                std::future::ready(registered)
            };

            let leased = ADMITTED_CONTROLLER
                .scope(
                    id,
                    lease_suspended_tab(app.handle(), &manager, tab, None, create),
                )
                .await;

            let BrowserCliResponse::TabLeaseAcquired { browser_id, .. } = leased else {
                panic!("lease not acquired: {leased:?}");
            };
            assert_eq!(browser_id, tab);
            let request = created.lock().expect("created").take().expect("created");
            assert_eq!(request.browser_id.as_deref(), Some(tab));
            assert_eq!(request.url, format!("{ORIGIN}/restored"));
            assert_eq!(
                request.visible,
                Some(false),
                "restored hidden, as the UI does"
            );
            assert_eq!(request.workspace_id.as_deref(), Some("mcp-restored"));
            let state = manager
                .get_state(tab)
                .expect("the lease restored the session");
            assert_eq!(state.browser_id, tab);
            let listed = manager.list_sessions_with_suspended();
            let entry = listed.iter().find(|summary| summary.browser_id == tab);
            assert!(
                !entry.expect("listed").suspended,
                "listed live once restored"
            );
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
            crate::ipc::browser_cli::start_browser_cli_server_for_test(
                app.handle().clone(),
                Arc::clone(&manager),
                &endpoint,
            )
            .expect("start browser CLI server");

            let id = with_state_for_test(pair);
            let controller = ServerTransport {
                endpoint,
                auth: Some(ControllerAuth {
                    id: id.to_string(),
                    secret: SECRET.into(),
                }),
            };
            let tab = session.browser_id;

            // Policy runs: a paired controller without a grant sees no tabs and may not observe.
            let listed = exchange(&controller, call(1, "browser_list", json!({}))).await;
            assert_eq!(listed["result"]["isError"], false, "{listed}");
            let sessions = listed["result"]["structuredContent"]["sessions"]
                .as_array()
                .expect("sessions");
            assert!(
                sessions
                    .iter()
                    .all(|summary| summary["browserId"] != json!(tab)),
                "{listed}"
            );
            let observed = exchange(
                &controller,
                call(2, "browser_snapshot", json!({ "tab_id": tab })),
            )
            .await;
            assert_eq!(observed["result"]["isError"], true, "{observed}");
            assert_eq!(
                tool_code(&observed),
                Some("BROWSER_FORBIDDEN"),
                "{observed}"
            );

            // With an interact grant the act is admitted; it then fails at the page (the ref
            // was never observed), not at the authority.
            with_state_for_test(|state| grant(state, id, &[GrantScope::Interact]));
            let generation = manager.get_state(&tab).expect("session state").generation;
            let act = json!({ "tab_id": tab, "generation": generation, "action": { "kind": "click", "ref": "d1.1" } });
            let admitted = exchange(&controller, call(3, "browser_act", act.clone())).await;
            let admitted_code = tool_code(&admitted);
            for refusal in [
                "BROWSER_CONTROLLER_REVOKED",
                "BROWSER_FORBIDDEN",
                "BROWSER_CONTROLLER_PAIRING_REQUIRED",
            ] {
                assert_ne!(admitted_code, Some(refusal), "{admitted}");
            }

            // Revoked: every call, act included, is refused by the authority.
            assert!(with_state_for_test(
                |state| state.revoke(&id, Instant::now())
            ));
            let revoked = exchange(&controller, call(4, "browser_act", act)).await;
            assert_eq!(revoked["result"]["isError"], true, "{revoked}");
            assert_eq!(
                tool_code(&revoked),
                Some("BROWSER_CONTROLLER_REVOKED"),
                "{revoked}"
            );
            let revoked_list = exchange(&controller, call(5, "browser_list", json!({}))).await;
            assert_eq!(
                tool_code(&revoked_list),
                Some("BROWSER_CONTROLLER_REVOKED"),
                "{revoked_list}"
            );
        }
    }
}

#[cfg(test)]
mod host_tests {
    use std::cell::RefCell;

    use super::*;
    use crate::browser::agent::wire::{AgentRequest, AgentResponse};
    use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse};

    struct HostRoutingFakeTransport {
        default_host: Option<String>,
        seen_hosts: RefCell<Vec<(Option<String>, BrowserCliRequest)>>,
        all_hosts_calls: RefCell<usize>,
        all_hosts_payload: Value,
    }

    impl HostRoutingFakeTransport {
        fn new(default_host: Option<&str>, all_hosts_payload: Value) -> Self {
            Self {
                default_host: default_host.map(str::to_string),
                seen_hosts: RefCell::new(Vec::new()),
                all_hosts_calls: RefCell::new(0),
                all_hosts_payload,
            }
        }
    }

    impl Transport for HostRoutingFakeTransport {
        async fn browser(&self, request: BrowserCliRequest) -> Result<BrowserCliResponse, String> {
            self.browser_on_host(None, request).await
        }

        async fn agent(&self, _request: AgentRequest) -> Result<AgentResponse, String> {
            Ok(AgentResponse::Pending {
                approval_id: "a1".into(),
            })
        }

        fn screenshot_path(&self) -> Result<String, String> {
            Ok("/tmp/fake-shot.png".into())
        }

        async fn browser_on_host(
            &self,
            host: Option<&str>,
            request: BrowserCliRequest,
        ) -> Result<BrowserCliResponse, String> {
            let effective = match host {
                Some("local") => None,
                Some(other) => Some(other.to_string()),
                None => self.default_host.clone(),
            };
            self.seen_hosts.borrow_mut().push((effective, request.clone()));
            Ok(match request {
                BrowserCliRequest::List => BrowserCliResponse::List {
                    sessions: Vec::new(),
                },
                BrowserCliRequest::Eval { .. } => BrowserCliResponse::Evaluated {
                    result: Some("2".into()),
                    truncated: false,
                },
                _ => BrowserCliResponse::Navigated,
            })
        }

        async fn list_all_hosts(&self) -> Result<Value, CallError> {
            *self.all_hosts_calls.borrow_mut() += 1;
            Ok(self.all_hosts_payload.clone())
        }

        fn default_host(&self) -> Option<&str> {
            self.default_host.as_deref()
        }
    }

    #[tokio::test]
    async fn every_registered_mcp_tool_declares_optional_host_property() {
        let transport = HostRoutingFakeTransport::new(None, json!({ "tabs": [], "hosts": [] }));
        let response = handle(
            &transport,
            Ok(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
        )
        .await
        .expect("tools/list response");
        let tools = response["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert!(!tools.is_empty(), "at least one MCP tool must be registered");
        for tool in tools {
            let name = tool["name"].as_str().unwrap_or("<unnamed>");
            let schema = &tool["inputSchema"];
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("tool `{name}` missing inputSchema.properties"));
            let host_prop = props
                .get("host")
                .unwrap_or_else(|| panic!("tool `{name}` missing optional `host` property"));
            assert_eq!(
                host_prop["type"], "string",
                "tool `{name}` host property must be string"
            );
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                assert!(
                    !required.iter().any(|entry| entry.as_str() == Some("host")),
                    "tool `{name}` must NOT mark `host` as required"
                );
            }
            if name == "browser_list" {
                assert!(
                    host_prop["description"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("all"),
                    "browser_list host description should document `all`"
                );
            }
        }
    }

    #[tokio::test]
    async fn browser_list_with_host_all_aggregates_online_machines_with_machine_id_tab_id_owner_and_state()
    {
        let aggregated = json!({
            "tabs": [
                {
                    "machineId": "m-local",
                    "hostId": "local",
                    "hostLabel": "macbook",
                    "tabId": "tab-desk-1",
                    "browserId": "b-desk-1",
                    "owner": "desktop",
                    "state": "live",
                    "url": "https://local.example/",
                    "visible": true
                },
                {
                    "machineId": "m-linux",
                    "hostId": "https://relay.test/host/m-linux",
                    "hostLabel": "omarchy",
                    "tabId": "tab-hl-1",
                    "browserId": "headless-1",
                    "owner": "headless",
                    "state": "live",
                    "url": "https://linux.example/",
                    "visible": true
                },
                {
                    "machineId": "m-linux",
                    "hostId": "https://relay.test/host/m-linux",
                    "hostLabel": "omarchy",
                    "tabId": "tab-asleep-1",
                    "browserId": "tab-asleep-1",
                    "owner": "none",
                    "state": "asleep",
                    "url": "https://asleep.example/",
                    "visible": false
                }
            ],
            "hosts": [
                { "hostId": "local", "machineId": "m-local", "online": true, "ok": true, "tabCount": 1 },
                { "hostId": "https://relay.test/host/m-linux", "machineId": "m-linux", "online": true, "ok": true, "tabCount": 2 }
            ]
        });
        let transport = HostRoutingFakeTransport::new(None, aggregated);
        let response = handle(
            &transport,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "browser_list",
                    "arguments": { "host": "all" }
                }
            })),
        )
        .await
        .expect("browser_list response");
        assert_eq!(*transport.all_hosts_calls.borrow(), 1);
        assert_eq!(response["result"]["isError"], false, "{response}");
        let tabs = response["result"]["structuredContent"]["tabs"]
            .as_array()
            .expect("tabs array");
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0]["machineId"], "m-local");
        assert_eq!(tabs[0]["tabId"], "tab-desk-1");
        assert_eq!(tabs[0]["owner"], "desktop");
        assert_eq!(tabs[0]["state"], "live");
        assert_eq!(tabs[1]["machineId"], "m-linux");
        assert_eq!(tabs[1]["tabId"], "tab-hl-1");
        assert_eq!(tabs[1]["owner"], "headless");
        assert_eq!(tabs[1]["state"], "live");
        assert_eq!(tabs[2]["machineId"], "m-linux");
        assert_eq!(tabs[2]["tabId"], "tab-asleep-1");
        assert_eq!(tabs[2]["owner"], "none");
        assert_eq!(tabs[2]["state"], "asleep");
    }

    #[tokio::test]
    async fn mcp_tool_call_routes_explicit_host_default_host_and_rejects_non_string_host() {
        let transport =
            HostRoutingFakeTransport::new(Some("default-box"), json!({ "tabs": [], "hosts": [] }));

        // Explicit host overrides default host.
        let eval_resp = handle(
            &transport,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "browser_eval",
                    "arguments": { "tab_id": "headless-1", "script": "1+1", "host": "omarchy" }
                }
            })),
        )
        .await
        .expect("eval response");
        assert_eq!(eval_resp["result"]["isError"], false);

        // Omitted host falls back to transport default host (`--host`).
        let _default_resp = handle(
            &transport,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "browser_list",
                    "arguments": {}
                }
            })),
        )
        .await
        .expect("default host response");

        // Explicit `"local"` targets local even when `--host` default is set.
        let _local_resp = handle(
            &transport,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "browser_list",
                    "arguments": { "host": "local" }
                }
            })),
        )
        .await
        .expect("local host response");

        let seen = transport.seen_hosts.borrow();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].0.as_deref(), Some("omarchy"));
        assert_eq!(seen[1].0.as_deref(), Some("default-box"));
        assert_eq!(seen[2].0.as_deref(), None);

        // Non-string host is rejected with INVALID_PARAMS.
        let bad = handle(
            &transport,
            Ok(json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "tools/call",
                "params": {
                    "name": "browser_list",
                    "arguments": { "host": 42 }
                }
            })),
        )
        .await
        .expect("invalid params response");
        assert_eq!(bad["error"]["code"], INVALID_PARAMS);
    }
}
